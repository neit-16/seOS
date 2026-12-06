//! Intel 82574L (`e1000e`) and 82576 (`igb`), queue 0 of each direction, legacy
//! descriptors (and the 82576's advanced one-buffer receive descriptors).
//!
//! Registers: interrupt cause and masks and `CTRL` are free (a reset clears what is followed
//! here); a ring's base and length only while it is disabled, checked when `RCTL.EN` or
//! `TCTL.EN` is set, which also sets its head and tail to 0; `RCTL` only with 2048-byte buffers
//! and legacy descriptors. Tails only through `SYNC`, which copies each newly given descriptor
//! once from the driver's shadow, checks it and writes it into the real ring. Everything else is
//! refused: the other queues, `RFCTL` (extended descriptors), `PSRCTL` (split buffers); on the
//! 82576 also the queue enables, head write-back addresses and the registers' aliases.
//! The 82576 adds `SRRCTL` (one 2048-byte buffer per descriptor) and `MDIC` (its PHY: a reset
//! leaves the link down until autonegotiation restarts).

use core::sync::atomic::Ordering::Relaxed;

use dmacheck::{Denied, e1000 as e};

use crate::{Guard, Refused, reg_va, table, window, write_reg};

const CTRL: u64 = 0x0000;
const MDIC: u64 = 0x0020;
const ICR: u64 = 0x00c0;
const IMS: u64 = 0x00d0;
const IMC: u64 = 0x00d8;
const RCTL: u64 = 0x0100;
const TCTL: u64 = 0x0400;
/// Queue 0's registers (receive, transmit): base (low, high), length, then `SRRCTL` (82576),
/// head at +0x10, tail at +0x18. The 82576's are its own, not the 82574L's (aliases there).
fn queues(class: u64) -> [u64; 2] {
    if class == abi::dmaguard::IGB {
        [0xc000, 0xe000]
    } else {
        [0x2800, 0x3800]
    }
}
const EN: u64 = 1 << 1;
const RST: u64 = 1 << 26;

#[derive(Clone, Copy)]
struct Ring {
    /// Control offset of the real ring, its shadow's offset in the data zone.
    object: u64,
    shadow: u64,
    entries: u32,
    tail: u32,
}

#[derive(Default)]
pub struct State {
    /// Base and length registers as written (receive, transmit).
    base: [u64; 2],
    len: [u32; 2],
    /// Enabled rings.
    ring: [Option<Ring>; 2],
}

/// A register write: refused, or allowed (and followed) before `dmaguard` writes it.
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
    let class = table().windows[i].class.load(Relaxed);
    let igb = class == abi::dmaguard::IGB;
    let [rx, tx] = queues(class);
    let s = &mut guard.slots[i].e1000;
    match off {
        ICR | IMS | IMC => {}
        MDIC if igb => {}
        o if igb && o == rx + 0xc => e::srrctl(value as u32).map_err(|d| Refused(d, value))?,
        CTRL if value & RST != 0 => *s = State::default(),
        CTRL => {}
        RCTL => {
            e::rctl(value as u32).map_err(|d| Refused(d, value))?;
            enable(guard, i, 0, value & EN != 0)?;
        }
        TCTL => enable(guard, i, 1, value & EN != 0)?,
        // Base (low, high) and length, while the ring is off.
        o if (o & !0xf == rx || o & !0xf == tx) && o & 0xf < 0xc => {
            let k = (o & !0xf == tx) as usize;
            if s.ring[k].is_some() {
                return Err(Refused(Denied::Field, off));
            }
            match o & 0xf {
                0 => s.base[k] = s.base[k] & !0xffff_ffff | value,
                4 => s.base[k] = s.base[k] & 0xffff_ffff | value << 32,
                _ => s.len[k] = value as u32,
            }
        }
        _ => return Err(Refused(Denied::Field, off)),
    }
    Ok(())
}

/// Ring `k` (0: receive, 1: transmit) turned on or off. On: its base and length checked, its
/// head and tail set to 0 (no descriptor given to the card yet).
fn enable(guard: &mut Guard, i: usize, k: usize, on: bool) -> Result<(), Refused> {
    if !on {
        guard.slots[i].e1000.ring[k] = None;
        return Ok(());
    }
    if guard.slots[i].e1000.ring[k].is_some() {
        return Ok(());
    }
    let slot = &guard.slots[i];
    let (base, len) = (slot.e1000.base[k], slot.e1000.len[k]);
    let kind = [e::RX_RING, e::TX_RING][k];
    let entries = e::ring(base, len, kind, &slot.zones(i)).map_err(|d| Refused(d, base))?;
    let shadow = slot.shadow_of(base).ok_or(Refused(Denied::Object, base))?;
    let data = slot.data(i);
    if !data.holds(data.start.saturating_add(shadow), len as u64) {
        return Err(Refused(Denied::Buffer, shadow));
    }
    let object = base - table().windows[i].control_pa.load(Relaxed);
    let regs = queues(table().windows[i].class.load(Relaxed))[k];
    for at in [regs + 0x10, regs + 0x18] {
        let va = reg_va(i, 0, at, 4).ok_or(Refused(Denied::Field, at))?;
        write_reg(va, 4, 0);
    }
    guard.slots[i].e1000.ring[k] = Some(Ring {
        object,
        shadow,
        entries,
        tail: 0,
    });
    Ok(())
}

/// `SYNC` of the ring whose object is at control offset `obj`, up to `tail`: the descriptors
/// from the old tail to the new one copied once from the shadow, checked, written into the
/// real ring; then the tail register.
pub fn sync(guard: &mut Guard, i: usize, obj: u64, tail: u64) -> Result<u64, Refused> {
    let slot = &guard.slots[i];
    let k = (0..2)
        .find(|&k| slot.e1000.ring[k].is_some_and(|r| r.object == obj))
        .ok_or(Refused(Denied::Object, obj))?;
    let r = slot.e1000.ring[k].unwrap();
    if tail >= r.entries as u64 {
        return Err(Refused(Denied::Field, tail));
    }
    let z = slot.zones(i);
    let sh = window(i) + abi::dmaguard::W_DATA + r.shadow as usize;
    let real = window(i) + abi::dmaguard::W_CONTROL + obj as usize;
    let mut at = r.tail;
    while at as u64 != tail {
        let mut d = [0u8; 16];
        for (b, byte) in d.iter_mut().enumerate() {
            // SAFETY: the shadow spans `entries` descriptors of the data zone (checked when the
            // ring was enabled), mapped here; read once, then checked.
            *byte = unsafe { core::ptr::read_volatile((sh + at as usize * 16 + b) as *const u8) };
        }
        if k == 0 { e::rx(&d, &z) } else { e::tx(&d, &z) }.map_err(|d| Refused(d, at as u64))?;
        for (b, byte) in d.iter().enumerate() {
            // SAFETY: descriptor `at` of the real ring, a control object of `entries` of them.
            unsafe { core::ptr::write_volatile((real + at as usize * 16 + b) as *mut u8, *byte) };
        }
        at = (at + 1) % r.entries;
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    guard.slots[i].e1000.ring[k].as_mut().unwrap().tail = tail as u32;
    let off = queues(table().windows[i].class.load(Relaxed))[k] + 0x18;
    let va = reg_va(i, 0, off, 4).ok_or(Refused(Denied::Field, off))?;
    write_reg(va, 4, tail);
    Ok(tail)
}

/// Window `i`'s driver ended (`DROP`): the card is reset, so it holds no address of the old
/// driver's rings when the next one turns bus mastering back on.
pub fn release(i: usize) {
    if let Some(va) = reg_va(i, 0, CTRL, 4) {
        write_reg(va, 4, RST);
    }
}
