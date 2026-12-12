//! NVMe (ADR-51): submission queues shadowed, completion queues and identify data in control
//! objects the driver reads in place, PRP lists copied per command id.
//!
//! Registers: interrupt masks and completion-queue head doorbells are free; the admin queue's
//! size and addresses only while the controller is disabled, checked when it is enabled (with
//! 64-byte submission and 16-byte completion entries); submission-queue tail doorbells only
//! through `SYNC`. The block size the I/O checks use is read from the controller's own answer
//! to the last Identify of namespace 1, never from the driver.

use alloc::vec::Vec;
use core::sync::atomic::Ordering::Relaxed;

use dmacheck::{Denied, nvme as n};

use crate::{Guard, Refused, read_reg, reg_va, table, window, write_reg};

const CAP: u64 = 0x00;
const INTMS: u64 = 0x0c;
const INTMC: u64 = 0x10;
const CC: u64 = 0x14;
const AQA: u64 = 0x24;
const ASQ: u64 = 0x28;
const ACQ: u64 = 0x30;
const DOORBELLS: u64 = 0x1000;

#[derive(Clone, Copy)]
struct Sq {
    qid: u16,
    /// Its completion queue's id.
    cqid: u16,
    /// Control offset of the real queue, and its shadow's offset in the data zone.
    object: u64,
    shadow: u64,
    size: u16,
    tail: u16,
}

#[derive(Default)]
pub struct State {
    enabled: bool,
    aqa: u64,
    asq: u64,
    acq: u64,
    sqs: Vec<Sq>,
    /// The identify page holding namespace 1's data (the last Identify shown was CNS 0, NSID 1).
    identify: Option<u64>,
}

fn half(old: u64, off: u64, base: u64, width: u64, value: u64) -> u64 {
    match (width, off - base) {
        (8, _) => value,
        (_, 0) => old & !0xffff_ffff | value & 0xffff_ffff,
        _ => old & 0xffff_ffff | value << 32,
    }
}

/// Doorbell stride (`CAP.DSTRD`): doorbell `k` is at `DOORBELLS + (k << stride)`.
fn stride(i: usize) -> Result<u64, Refused> {
    let va = reg_va(i, 0, CAP + 4, 4).ok_or(Refused(Denied::Field, CAP))?;
    Ok(2 + (read_reg(va, 4) & 0xf))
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
    if bar != 0 {
        return Err(Refused(Denied::Field, off));
    }
    let slot = &mut guard.slots[i];
    let s = &mut slot.nvme;
    match off {
        INTMS | INTMC if width == 4 => {}
        AQA if width == 4 && !s.enabled => s.aqa = value,
        ASQ | 0x2c if !s.enabled => s.asq = half(s.asq, off, ASQ, width, value),
        ACQ | 0x34 if !s.enabled => s.acq = half(s.acq, off, ACQ, width, value),
        CC if width == 4 => {
            if value & 1 == 0 {
                (s.enabled, s.identify) = (false, None);
                s.sqs.clear();
            } else if !s.enabled {
                // 64-byte submission and 16-byte completion entries: the sizes checked below.
                if value >> 16 & 0xf != 6 || value >> 20 & 0xf != 4 {
                    return Err(Refused(Denied::Field, value));
                }
                let (asq, acq, aqa) = (s.asq, s.acq, s.aqa);
                let z = slot.zones(i);
                let sq = z.start_of(asq, n::SQ)?;
                let cq = z.start_of(acq, n::CQ)?;
                let (sqs, cqs) = ((aqa & 0xfff) + 1, (aqa >> 16 & 0xfff) + 1);
                if sqs * 64 > sq.len || cqs * 16 > cq.len {
                    return Err(Refused(Denied::Field, aqa));
                }
                let control = table().windows[i].control_pa.load(Relaxed);
                let shadow = slot.shadow_of(asq).ok_or(Refused(Denied::Object, asq))?;
                let s = &mut guard.slots[i].nvme;
                s.sqs.push(Sq {
                    qid: 0,
                    cqid: 0,
                    object: asq - control,
                    shadow,
                    size: sqs as u16,
                    tail: 0,
                });
                s.enabled = true;
            }
        }
        // Completion-queue head doorbells (odd ones); tails are `SYNC`'s.
        o if o >= DOORBELLS && width == 4 && ((o - DOORBELLS) >> stride(i)?) & 1 == 1 => {}
        _ => return Err(Refused(Denied::Field, off)),
    }
    Ok(())
}

/// `SYNC` of the submission queue at control offset `obj` up to `tail`: each new entry copied
/// once from the shadow and checked (and a PRP list with it), then the tail doorbell.
pub fn sync(guard: &mut Guard, i: usize, obj: u64, tail: u64) -> Result<u64, Refused> {
    let slot = &guard.slots[i];
    let k = slot
        .nvme
        .sqs
        .iter()
        .position(|q| q.object == obj)
        .ok_or(Refused(Denied::Object, obj))?;
    let q = slot.nvme.sqs[k];
    if tail >= q.size as u64 {
        return Err(Refused(Denied::Field, tail));
    }
    let data = slot.data(i);
    if !data.holds(data.start.saturating_add(q.shadow), q.size as u64 * 64) {
        return Err(Refused(Denied::Buffer, q.shadow));
    }
    let control = table().windows[i].control_pa.load(Relaxed);
    let lists = slot
        .objects
        .iter()
        .copied()
        .find(|o| o.kind == n::PRP_LISTS);
    let sh = window(i) + abi::dmaguard::W_DATA + q.shadow as usize;
    let real = window(i) + abi::dmaguard::W_CONTROL + obj as usize;
    let mut e = q.tail;
    let mut created = Vec::new();
    let mut identify = slot.nvme.identify;
    let mut deleted = Vec::new();
    while e as u64 != tail {
        let mut cmd = [0u32; 16];
        for (w, word) in cmd.iter_mut().enumerate() {
            // SAFETY: the shadow spans `size` entries of the data zone (checked above), mapped
            // here; read once, then checked.
            *word =
                unsafe { core::ptr::read_volatile((sh + e as usize * 64 + w * 4) as *const u32) };
        }
        let z = slot.zones(i);
        if q.qid == 0 {
            n::admin(&cmd, &z).map_err(|d| Refused(d, cmd[0] as u64))?;
            let prp1 = cmd[6] as u64 | (cmd[7] as u64) << 32;
            match cmd[0] & 0xff {
                0x01 => {
                    let shadow = slot.shadow_of(prp1).ok_or(Refused(Denied::Object, prp1))?;
                    created.push(Sq {
                        qid: cmd[10] as u16,
                        cqid: (cmd[11] >> 16) as u16,
                        object: prp1 - control,
                        shadow,
                        size: ((cmd[10] >> 16) + 1) as u16,
                        tail: 0,
                    });
                }
                0x00 => deleted.push(cmd[10] as u16),
                0x06 => identify = (cmd[10] & 0xff == 0 && cmd[1] == 1).then_some(prp1),
                _ => {}
            }
        } else {
            let op = cmd[0] & 0xff;
            if op != 0 && cmd[1] != 1 {
                return Err(Refused(Denied::Field, cmd[1] as u64)); // namespace 1 only
            }
            let lbads = match identify {
                // FLBAS selects the LBA format; its LBADS is the block size's log2.
                Some(pa) => {
                    let va = window(i) + abi::dmaguard::W_CONTROL + (pa - control) as usize;
                    // The controller wrote it: read memory, not a stale line (ADR-58).
                    libos::dma::from_device(va, abi::PAGE);
                    // SAFETY: the identify page is a control object of this driver, mapped here.
                    let b = |at: usize| unsafe { core::ptr::read_volatile((va + at) as *const u8) };
                    b(128 + 4 * (b(26) & 0xf) as usize + 2)
                }
                None => 0, // refused by `io` (not 9 to 12)
            };
            let cid = (cmd[0] >> 16) as usize;
            let mut list = [0u64; n::LIST];
            let lists = lists.unwrap_or(dmacheck::Object {
                kind: 0,
                pa: 0,
                len: 0,
            });
            let list_shadow = slot.shadow_of(lists.pa);
            if let Some(ls) = list_shadow
                && cid < 32
                && data.holds(data.start.saturating_add(ls) + cid as u64 * 128, 128)
            {
                let at = window(i) + abi::dmaguard::W_DATA + ls as usize + cid * 128;
                for (k, entry) in list.iter_mut().enumerate() {
                    // SAFETY: inside the data zone (checked), mapped here; read once.
                    *entry = unsafe { core::ptr::read_volatile((at + 8 * k) as *const u64) };
                }
            }
            let used = match n::io(&cmd, &list, &lists, lbads, &z) {
                Ok(used) => used,
                // Test builds only (`dmatest smmu`): the command reaches the device unchecked.
                Err(_) if crate::bypass(i) => 0,
                Err(d) => return Err(Refused(d, cmd[0] as u64)),
            };
            if used > 0 {
                let at = window(i)
                    + abi::dmaguard::W_CONTROL
                    + (lists.pa - control) as usize
                    + cid * 128;
                for (k, entry) in list[..used].iter().enumerate() {
                    // SAFETY: this command's list in the PRP lists object (checked by `io`).
                    unsafe { core::ptr::write_volatile((at + 8 * k) as *mut u64, *entry) };
                }
            }
        }
        for (w, word) in cmd.iter().enumerate() {
            // SAFETY: entry `e` of the real queue (a control object of `size` entries).
            unsafe {
                core::ptr::write_volatile((real + e as usize * 64 + w * 4) as *mut u32, *word)
            };
        }
        e = (e + 1) % q.size;
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    // The PRP lists object, written beside the queue (ADR-58).
    if let Some(l) = lists {
        guard.slots[i].touch(l.pa - control, l.len);
    }
    let s = &mut guard.slots[i].nvme;
    s.identify = identify;
    s.sqs[k].tail = tail as u16;
    s.sqs.retain(|q| q.qid == 0 || !deleted.contains(&q.qid));
    for c in created {
        if c.qid != 0 && !s.sqs.iter().any(|q| q.qid == c.qid) {
            s.sqs.push(c);
        }
    }
    let off = DOORBELLS + ((2 * q.qid as u64) << stride(i)?);
    let va = reg_va(i, 0, off, 4).ok_or(Refused(Denied::Field, off))?;
    write_reg(va, 4, tail);
    Ok(tail)
}

/// Window `i`'s driver ended (`DROP`, before `init` stops bus mastering): its I/O queues are
/// deleted through the admin queue, submission queues first, so the reset its next driver does
/// leaves no completion uncounted (QEMU, ADR-48). Each waits a bounded time.
pub fn release(guard: &mut Guard, i: usize) {
    let s = &guard.slots[i].nvme;
    let Some(admin) = s.sqs.iter().find(|q| q.qid == 0).copied() else {
        return;
    };
    if !s.enabled {
        return;
    }
    let control = table().windows[i].control_pa.load(Relaxed);
    let (cq, cqs) = (s.acq - control, (s.aqa >> 16 & 0xfff) + 1);
    let ios = s.sqs.iter().filter(|q| q.qid != 0);
    let mut work: Vec<(u32, u16)> = ios.clone().map(|q| (0x00, q.qid)).collect();
    work.extend(ios.map(|q| (0x04, q.cqid)));
    let real = window(i) + abi::dmaguard::W_CONTROL + admin.object as usize;
    let cq = window(i) + abi::dmaguard::W_CONTROL + cq as usize;
    let mut tail = admin.tail;
    for (k, (op, qid)) in work.into_iter().enumerate() {
        let cid = 0xff00 | k as u32;
        let mut cmd = [0u32; 16];
        (cmd[0], cmd[10]) = (op | cid << 16, qid as u32);
        for (w, word) in cmd.iter().enumerate() {
            let at = real + tail as usize * 64 + w * 4;
            // SAFETY: entry `tail` of the real admin queue, a control object mapped here.
            unsafe { core::ptr::write_volatile(at as *mut u32, *word) };
        }
        tail = (tail + 1) % admin.size;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        // The entry just written, in memory before the doorbell (ADR-58).
        let written = (tail as usize + admin.size as usize - 1) % admin.size as usize;
        libos::dma::to_device(real + written * 64, 64);
        if let Some(va) = reg_va(i, 0, DOORBELLS, 4) {
            write_reg(va, 4, tail as u64);
        }
        // Its completion: an entry with its command id (dword 3, low half). Read, it is counted
        // out (the admin completion head doorbell): a completion left unread when the next
        // driver resets the controller would hold the INTx line up for good (ADR-48).
        'wait: for _ in 0..2_000_000 {
            libos::dma::from_device(cq, cqs as usize * 16);
            for e in 0..cqs as usize {
                // SAFETY: the admin completion queue, a control object mapped here.
                let dw3 = unsafe { core::ptr::read_volatile((cq + e * 16 + 12) as *const u32) };
                if dw3 & 0xffff == cid {
                    if let Ok(stride) = stride(i)
                        && let Some(va) = reg_va(i, 0, DOORBELLS + (1 << stride), 4)
                    {
                        write_reg(va, 4, (e as u64 + 1) % cqs);
                    }
                    break 'wait;
                }
            }
        }
    }
}
