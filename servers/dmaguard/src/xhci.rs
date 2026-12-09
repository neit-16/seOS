//! xHCI (ADR-51): command and transfer rings, input contexts and the device context base
//! address array shadowed; output contexts and the event ring in control objects the driver
//! reads in place; the event ring segment table and the scratchpad made here.
//!
//! Registers: run/stop, status, port control, interrupter 0's management and doorbells are
//! free; the 64-bit address registers (`CRCR`, `DCBAAP`, `ERSTBA`, `ERDP`) are written once
//! both halves are known and the whole address is checked; `ERSTSZ` at most the one segment
//! `dmaguard` describes. Everything else (extended capabilities, other interrupters) is refused.

use alloc::vec::Vec;
use core::sync::atomic::Ordering::Relaxed;

use dmacheck::{Denied, Object, xhci as x};

use crate::{Guard, Refused, read_reg, reg_va, table, window, write_reg};

#[derive(Default)]
pub struct State {
    /// Low halves written, waiting for their high half: register offset, value.
    halves: Vec<(u64, u64)>,
}

/// Where the controller's register groups are (offsets in BAR 0), and its context size.
struct Layout {
    op: u64,
    rt: u64,
    db: u64,
    ports: u64,
    csz: usize,
}

fn layout(i: usize) -> Result<Layout, Refused> {
    let r = |off: u64| {
        reg_va(i, 0, off, 4)
            .map(|va| read_reg(va, 4))
            .ok_or(Refused(Denied::Field, off))
    };
    Ok(Layout {
        op: r(0)? & 0xff,
        rt: r(0x18)? & !0x1f,
        db: r(0x14)? & !3,
        ports: r(0x04)? >> 24,
        csz: if r(0x10)? & 1 << 2 != 0 { 64 } else { 32 },
    })
}

/// What a write to `off` is.
enum Field {
    Free,
    /// A 64-bit address register; this half is the high one.
    Address(u64, bool),
    EventSegments,
}

fn field(l: &Layout, off: u64) -> Option<Field> {
    let in_ports = |o: u64| o >= l.op + 0x400 && o < l.op + 0x400 + 0x10 * l.ports;
    Some(match off {
        o if o == l.op || o == l.op + 0x04 || o == l.op + 0x14 || o == l.op + 0x38 => Field::Free,
        o if in_ports(o) => Field::Free,
        o if o == l.op + 0x18 || o == l.op + 0x1c => Field::Address(l.op + 0x18, o != l.op + 0x18),
        o if o == l.op + 0x30 || o == l.op + 0x34 => Field::Address(l.op + 0x30, o != l.op + 0x30),
        o if o == l.rt + 0x20 || o == l.rt + 0x24 => Field::Free,
        o if o == l.rt + 0x28 => Field::EventSegments,
        o if o == l.rt + 0x30 || o == l.rt + 0x34 => Field::Address(l.rt + 0x30, o != l.rt + 0x30),
        o if o == l.rt + 0x38 || o == l.rt + 0x3c => Field::Address(l.rt + 0x38, o != l.rt + 0x38),
        o if o >= l.db && o < l.db + 4 * 256 => Field::Free,
        _ => return None,
    })
}

/// A register write (4 bytes, BAR 0): checked and written here.
pub fn reg(
    guard: &mut Guard,
    i: usize,
    bar: usize,
    off: u64,
    width: u64,
    value: u64,
) -> Result<(), Refused> {
    if bar != 0 || width != 4 {
        return Err(Refused(Denied::Field, off));
    }
    let l = layout(i)?;
    let va = |o: u64| reg_va(i, 0, o, 4).ok_or(Refused(Denied::Field, o));
    match field(&l, off).ok_or(Refused(Denied::Field, off))? {
        Field::Free => write_reg(va(off)?, 4, value),
        Field::EventSegments => {
            if value > 1 {
                return Err(Refused(Denied::Field, value)); // dmaguard's table has one segment
            }
            write_reg(va(off)?, 4, value);
        }
        Field::Address(base, false) => {
            let s = &mut guard.slots[i].xhci;
            s.halves.retain(|h| h.0 != base);
            s.halves.push((base, value & 0xffff_ffff));
        }
        Field::Address(base, true) => {
            let slot = &guard.slots[i];
            let lo = slot
                .xhci
                .halves
                .iter()
                .find(|h| h.0 == base)
                .map(|h| h.1)
                .ok_or(Refused(Denied::Field, off))?;
            let full = value << 32 | lo;
            let z = slot.zones(i);
            match base {
                b if b == l.op + 0x18 => x::crcr(full, &z)?,
                b if b == l.op + 0x30 => z.start_of(full, x::DCBAA).map(|_| ())?,
                b if b == l.rt + 0x30 => z.start_of(full, x::ERST).map(|_| ())?,
                _ => x::erdp(full, &z)?,
            }
            write_reg(va(base)?, 4, lo);
            write_reg(va(base + 4)?, 4, value);
            guard.slots[i].xhci.halves.retain(|h| h.0 != base);
        }
    }
    Ok(())
}

/// `OBJECT` of the kinds `dmaguard` fills itself: the scratchpad (`len` pages, and the array
/// that lists them: its offset is the reply) and the event ring segment table (one entry, the
/// last event ring made).
pub fn object(guard: &mut Guard, i: usize, kind: u8, len: u64) -> Result<Option<u64>, Refused> {
    let control = table().windows[i].control_pa.load(Relaxed);
    let at = |off: u64| window(i) + abi::dmaguard::W_CONTROL + off as usize;
    match kind {
        x::SCRATCH => {
            if len == 0 || len > 64 {
                return Err(Refused(Denied::Field, len));
            }
            let array = guard.object(i, x::SCRATCH, 8 * len)?;
            for k in 0..len as usize {
                let page = guard.object(i, x::SCRATCH_PAGE, abi::PAGE as u64)?;
                // SAFETY: entry `k` of the array, a control object mapped here.
                unsafe {
                    core::ptr::write_volatile((at(array) + 8 * k) as *mut u64, control + page)
                };
            }
            guard.slots[i].touch(array, 8 * len);
            Ok(Some(array))
        }
        x::ERST => {
            let ring: Object = guard.slots[i]
                .objects
                .iter()
                .rev()
                .copied()
                .find(|o| o.kind == x::EVENT_RING)
                .ok_or(Refused(Denied::Object, 0))?;
            let erst = guard.object(i, x::ERST, 64)?;
            // SAFETY: the segment table, a control object mapped here: base, then size in TRBs.
            unsafe {
                core::ptr::write_volatile(at(erst) as *mut u64, ring.pa);
                core::ptr::write_volatile((at(erst) + 8) as *mut u32, (ring.len / 16) as u32);
            }
            guard.slots[i].touch(erst, 64);
            Ok(Some(erst))
        }
        x::SCRATCH_PAGE => Err(Refused(Denied::Kind, len)),
        _ => Ok(None),
    }
}

/// `SYNC` of the shadowed object at control offset `obj`: `count` entries from `from` (TRBs of
/// a ring, or DCBAA entries), each copied once and checked; a command's input context with it.
pub fn sync(guard: &mut Guard, i: usize, obj: u64, arg: u64) -> Result<u64, Refused> {
    let slot = &guard.slots[i];
    let o = slot.object_at(i, obj).ok_or(Refused(Denied::Object, obj))?;
    let shadow = slot.shadow_of(o.pa).ok_or(Refused(Denied::Object, obj))?;
    let data = slot.data(i);
    if !data.holds(data.start.saturating_add(shadow), o.len) {
        return Err(Refused(Denied::Buffer, shadow));
    }
    let (from, count) = ((arg >> 16 & 0xffff) as usize, (arg & 0xffff) as usize);
    let control = table().windows[i].control_pa.load(Relaxed);
    let sh = window(i) + abi::dmaguard::W_DATA + shadow as usize;
    let real = window(i) + abi::dmaguard::W_CONTROL + obj as usize;
    let z = slot.zones(i);
    // SAFETY (accesses below): `sh` spans the object's length of the data zone, `real` the
    // object, both mapped here; each value is read once from the shadow, then checked.
    let read = |at: usize| unsafe { core::ptr::read_volatile(at as *const u32) };
    let write = |at: usize, v: u32| unsafe { core::ptr::write_volatile(at as *mut u32, v) };
    if o.kind == x::DCBAA {
        let entries = (o.len / 8) as usize;
        if count > entries {
            return Err(Refused(Denied::Field, arg));
        }
        for k in 0..count {
            let e = (from + k) % entries;
            let v = read(sh + 8 * e) as u64 | (read(sh + 8 * e + 4) as u64) << 32;
            x::dcbaa(e, v, &z).map_err(|d| Refused(d, v))?;
            write(real + 8 * e, v as u32);
            write(real + 8 * e + 4, (v >> 32) as u32);
        }
        return Ok(count as u64);
    }
    if o.kind != x::COMMAND_RING && o.kind != x::TRANSFER_RING {
        return Err(Refused(Denied::Kind, o.kind as u64));
    }
    if arg >> 32 & 1 != 0 {
        // A reused ring: what its last owner left must not run.
        for w in 0..(o.len / 4) as usize {
            write(real + 4 * w, 0);
        }
    }
    let entries = (o.len / 16) as usize;
    if count > entries {
        return Err(Refused(Denied::Field, arg));
    }
    let csz = layout(i)?.csz;
    // Input contexts written (control offset, length): cleaned with the ring (ADR-58).
    let mut inputs = Vec::new();
    for k in 0..count {
        let e = (from + k) % entries;
        let mut t = [0u8; 16];
        for (w, chunk) in t.chunks_mut(4).enumerate() {
            chunk.copy_from_slice(&read(sh + 16 * e + 4 * w).to_le_bytes());
        }
        if o.kind == x::TRANSFER_RING {
            x::transfer(&t, &o, &z).map_err(|d| Refused(d, e as u64))?;
        } else if let Some(input) = x::command(&t, &o, &z).map_err(|d| Refused(d, e as u64))? {
            // The input context, copied from its shadow and checked before the command shows.
            let ctx = slot
                .object_at(i, input - control)
                .ok_or(Refused(Denied::Object, input))?;
            let cs = slot
                .shadow_of(input)
                .ok_or(Refused(Denied::Object, input))?;
            let bytes = 33 * csz;
            if (bytes as u64) > ctx.len || !data.holds(data.start.saturating_add(cs), bytes as u64)
            {
                return Err(Refused(Denied::Field, input));
            }
            let mut c = Vec::with_capacity(bytes);
            for w in 0..bytes / 4 {
                let at = window(i) + abi::dmaguard::W_DATA + cs as usize + 4 * w;
                c.extend_from_slice(&read(at).to_le_bytes());
            }
            x::input_context(&c, csz, &z).map_err(|d| Refused(d, input))?;
            inputs.push((input - control, ctx.len));
            let to = window(i) + abi::dmaguard::W_CONTROL + (input - control) as usize;
            for (w, chunk) in c.chunks(4).enumerate() {
                write(
                    to + 4 * w,
                    u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                );
            }
        }
        // The control word, with the cycle bit, last: the controller never sees half a TRB.
        for w in 0..3 {
            write(
                real + 16 * e + 4 * w,
                u32::from_le_bytes([t[4 * w], t[4 * w + 1], t[4 * w + 2], t[4 * w + 3]]),
            );
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        write(
            real + 16 * e + 12,
            u32::from_le_bytes([t[12], t[13], t[14], t[15]]),
        );
    }
    for (off, len) in inputs {
        guard.slots[i].touch(off, len);
    }
    Ok(count as u64)
}
