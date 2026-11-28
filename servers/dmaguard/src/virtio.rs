//! virtio split queues, PCI and MMIO (version 2) transports (ADR-51).
//!
//! Registers: feature negotiation, status, interrupt acknowledgement and the device's own
//! configuration are free; a queue's size and addresses only while it is disabled, and enabling
//! it checks them (`dmacheck` kinds `DESC`: descriptor table then available ring, as
//! `virtio-drivers` lays them out; `USED`). Notifications are `dmaguard`'s, after a `SYNC`.

use core::sync::atomic::Ordering::Relaxed;

use abi::dmaguard as g;
use dmacheck::{Denied, virtio as v};

use crate::{Guard, Refused, read_reg, reg_va, table, window, write_reg};

/// Queues followed per driver (virtio-net: 2; virtio-rng: 1).
const QUEUES: usize = 4;
/// The largest queue accepted.
const MAX_SIZE: u64 = 256;
/// `VIRTIO_F_RING_PACKED` (bit 34): another ring format, which `dmacheck` does not read.
const PACKED: u64 = 1 << (34 - 32);

#[derive(Default, Clone, Copy)]
struct Queue {
    /// What `dmaguard` wrote while it was disabled: size; descriptor, driver, device areas.
    size: u64,
    addr: [u64; 3],
    enabled: bool,
    /// Available entries shown to the device so far.
    seen: u16,
    /// Where its notification goes: BAR slot and offset.
    notify: (usize, u64),
}

/// A PCI capability's place: BAR slot, offset, length.
#[derive(Default, Clone, Copy)]
struct Place {
    bar: usize,
    off: u64,
    len: u64,
}

#[derive(Default)]
pub struct State {
    /// PCI: common configuration, notifications (and their multiplier), device configuration.
    common: Option<Place>,
    notify: Place,
    multiplier: u64,
    device: Place,
    feature_select: u64,
    queue_select: u64,
    queues: [Queue; QUEUES],
}

/// What a register write does.
#[derive(Clone, Copy)]
enum Field {
    Free,
    FeatureSelect,
    Feature,
    Status,
    QueueSelect,
    QueueSize,
    QueueEnable,
    /// Descriptor, driver or device area; high half.
    QueueAddr(usize, bool),
}

/// A virtio PCI capability of `kind` in the configuration page mapped at `va`.
fn capability(va: usize, kind: u8) -> Option<(Place, u64)> {
    let byte = |off: usize| {
        // SAFETY: init mapped the 4 KiB configuration page at `va`; offsets stay below 256.
        unsafe { core::ptr::read_volatile((va + (off & 0xff)) as *const u8) }
    };
    let word =
        |off: usize| u32::from_le_bytes([byte(off), byte(off + 1), byte(off + 2), byte(off + 3)]);
    let mut cap = (byte(0x34) & !3) as usize;
    for _ in 0..48 {
        if cap == 0 {
            return None;
        }
        if byte(cap) == 0x09 && byte(cap + 3) == kind {
            let place = Place {
                bar: byte(cap + 4) as usize,
                off: word(cap + 8) as u64,
                len: word(cap + 12) as u64,
            };
            return Some((place, word(cap + 16) as u64));
        }
        cap = (byte(cap + 1) & !3) as usize;
    }
    None
}

impl State {
    /// PCI: finds the capabilities once.
    fn places(&mut self, i: usize) -> Option<Place> {
        if self.common.is_none() && table().windows[i].config.load(Relaxed) != 0 {
            let va = window(i) + g::W_CONFIG;
            self.common = capability(va, 1).map(|c| c.0);
            (self.notify, self.multiplier) = capability(va, 2).unwrap_or_default();
            self.device = capability(va, 4).map(|c| c.0).unwrap_or_default();
        }
        self.common
    }
}

/// A virtio-mmio transport's offset in its page.
fn mmio_base(i: usize) -> u64 {
    table().windows[i].bar_pa[g::BAR_MMIO].load(Relaxed) & (abi::PAGE as u64 - 1)
}

fn inside(p: Place, bar: usize, off: u64) -> Option<u64> {
    (p.bar == bar && off >= p.off && off - p.off < p.len).then(|| off - p.off)
}

/// What the write at `off` of BAR slot `bar` is.
fn field(s: &mut State, i: usize, mmio: bool, bar: usize, off: u64) -> Option<Field> {
    let (rel, map): (u64, &[(u64, Field)]) = if mmio {
        if bar != g::BAR_MMIO {
            return None;
        }
        // The transport's registers start at its address within the page; 0x100 of them,
        // then 0x100 of device configuration.
        let rel = off.checked_sub(mmio_base(i))?;
        if rel >= 0x200 {
            return None;
        }
        if rel >= 0x100 {
            return Some(Field::Free);
        }
        (
            rel,
            &[
                (0x14, Field::Free),
                (0x20, Field::Feature),
                (0x24, Field::FeatureSelect),
                (0x30, Field::QueueSelect),
                (0x38, Field::QueueSize),
                (0x44, Field::QueueEnable),
                (0x64, Field::Free),
                (0x70, Field::Status),
                (0x80, Field::QueueAddr(0, false)),
                (0x84, Field::QueueAddr(0, true)),
                (0x90, Field::QueueAddr(1, false)),
                (0x94, Field::QueueAddr(1, true)),
                (0xa0, Field::QueueAddr(2, false)),
                (0xa4, Field::QueueAddr(2, true)),
            ],
        )
    } else {
        let common = s.places(i)?;
        if inside(s.device, bar, off).is_some() {
            return Some(Field::Free);
        }
        (
            inside(common, bar, off)?,
            &[
                (0x00, Field::Free),
                (0x08, Field::FeatureSelect),
                (0x0c, Field::Feature),
                (0x10, Field::Free),
                (0x14, Field::Status),
                (0x16, Field::QueueSelect),
                (0x18, Field::QueueSize),
                (0x1a, Field::Free),
                (0x1c, Field::QueueEnable),
                (0x20, Field::QueueAddr(0, false)),
                (0x24, Field::QueueAddr(0, true)),
                (0x28, Field::QueueAddr(1, false)),
                (0x2c, Field::QueueAddr(1, true)),
                (0x30, Field::QueueAddr(2, false)),
                (0x34, Field::QueueAddr(2, true)),
            ],
        )
    };
    map.iter().find(|(o, _)| *o == rel).map(|(_, f)| *f)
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
    let mmio = table().windows[i].class.load(Relaxed) == g::VIRTIO_MMIO;
    let s = &mut guard.slots[i].virtio;
    let f = field(s, i, mmio, bar, off).ok_or(Refused(Denied::Field, 1 << 48 | off))?;
    let selected = s.queue_select as usize;
    let disabled = |s: &State| selected < QUEUES && !s.queues[selected].enabled;
    match f {
        Field::Free => {}
        Field::FeatureSelect => s.feature_select = value,
        Field::Feature => {
            if s.feature_select == 1 && value & PACKED != 0 {
                return Err(Refused(Denied::Kind, value));
            }
        }
        Field::Status => {
            if value == 0 {
                s.queues = [Queue::default(); QUEUES]; // a reset disables every queue
            }
        }
        Field::QueueSelect => s.queue_select = value,
        Field::QueueSize if disabled(s) => s.queues[selected].size = value,
        Field::QueueAddr(k, hi) if disabled(s) => {
            let q = &mut s.queues[selected];
            q.addr[k] = match (width, hi) {
                (8, _) => value,
                (_, false) => q.addr[k] & !0xffff_ffff | value & 0xffff_ffff,
                (_, true) => q.addr[k] & 0xffff_ffff | value << 32,
            };
        }
        Field::QueueEnable if disabled(s) && value == 1 => {
            let notify = notify(s, i, mmio, selected)?;
            let slot = &guard.slots[i];
            let q = slot.virtio.queues[selected];
            let z = slot.zones(i);
            let n = q.size;
            if n == 0 || n > MAX_SIZE {
                return Err(Refused(Denied::Field, n));
            }
            let desc = z.start_of(q.addr[0], v::DESC)?;
            if desc.len < 16 * n + 6 + 2 * n || q.addr[1] != q.addr[0] + 16 * n {
                return Err(Refused(Denied::Object, q.addr[1]));
            }
            if z.start_of(q.addr[2], v::USED)?.len < 6 + 8 * n {
                return Err(Refused(Denied::Object, q.addr[2]));
            }
            let q = &mut guard.slots[i].virtio.queues[selected];
            (q.enabled, q.seen, q.notify) = (true, 0, notify);
        }
        _ => return Err(Refused(Denied::Field, 2 << 48 | s.queue_select << 32 | off)),
    }
    Ok(())
}

/// Where queue `q`'s notifications go.
fn notify(s: &mut State, i: usize, mmio: bool, q: usize) -> Result<(usize, u64), Refused> {
    if mmio {
        return Ok((g::BAR_MMIO, mmio_base(i) + 0x50));
    }
    let common = s.places(i).ok_or(Refused(Denied::Field, 0))?;
    // queue_notify_off of the selected queue (it is selected: `dmaguard` wrote the select).
    let va = reg_va(i, common.bar, common.off + 0x1e, 2).ok_or(Refused(Denied::Field, 0))?;
    let off = s.notify.off + read_reg(va, 2) * s.multiplier;
    if q >= QUEUES || inside(s.notify, s.notify.bar, off).is_none() {
        return Err(Refused(Denied::Field, off));
    }
    Ok((s.notify.bar, off))
}

/// `SYNC` of the queue whose descriptor table is the object at control offset `obj`, from the
/// driver's shadow at data offset `shadow`: new available entries and the chains they name,
/// each descriptor copied once and checked; then a notification.
pub fn sync(guard: &mut Guard, i: usize, obj: u64, shadow: u64) -> Result<u64, Refused> {
    let slot = &guard.slots[i];
    let o = slot.object_at(i, obj).ok_or(Refused(Denied::Object, obj))?;
    let k = slot
        .virtio
        .queues
        .iter()
        .position(|q| q.enabled && q.addr[0] == o.pa)
        .ok_or(Refused(Denied::Object, obj))?;
    let q = slot.virtio.queues[k];
    let n = q.size as usize;
    let bytes = (16 * n + 6 + 2 * n) as u64;
    let data = slot.data(i);
    if !data.holds(data.start.saturating_add(shadow), bytes) {
        return Err(Refused(Denied::Buffer, shadow));
    }
    let z = slot.zones(i);
    let sh = window(i) + g::W_DATA + shadow as usize;
    let real = window(i) + g::W_CONTROL + obj as usize;
    let avail = 16 * n;
    // SAFETY (all accesses below): `sh` spans `bytes` of the driver's data zone and `real` the
    // object (checked at enable to hold as much), both mapped here; u16 fields are aligned
    // (descriptors are 16 bytes, the available ring follows them). The driver may change its
    // shadow meanwhile: each value is read once, then checked.
    let r16 = |at: usize| unsafe { core::ptr::read_volatile(at as *const u16) };
    let w16 = |at: usize, v: u16| unsafe { core::ptr::write_volatile(at as *mut u16, v) };
    let idx = r16(sh + avail + 2);
    let count = idx.wrapping_sub(q.seen) as usize;
    if count > n {
        return Err(Refused(Denied::Field, count as u64));
    }
    for e in 0..count {
        let at = (q.seen as usize + e) % n;
        let head = r16(sh + avail + 4 + 2 * at);
        v::avail(head, n as u16)?;
        let mut d = head as usize;
        let mut steps = 0;
        loop {
            let mut desc = [0u8; 16];
            for (b, byte) in desc.iter_mut().enumerate() {
                *byte = unsafe { core::ptr::read_volatile((sh + 16 * d + b) as *const u8) };
            }
            v::desc(&desc, n as u16, &z).map_err(|e| Refused(e, d as u64))?;
            for (b, byte) in desc.iter().enumerate() {
                unsafe { core::ptr::write_volatile((real + 16 * d + b) as *mut u8, *byte) };
            }
            steps += 1;
            if u16::from_le_bytes([desc[12], desc[13]]) & v::NEXT == 0 {
                break;
            }
            if steps == n {
                return Err(Refused(Denied::Field, head as u64)); // a loop
            }
            d = u16::from_le_bytes([desc[14], desc[15]]) as usize;
        }
        w16(real + avail + 4 + 2 * at, head);
    }
    // Flags (no interrupts wanted) and the used event index carry no address.
    w16(real + avail, r16(sh + avail) & 1);
    w16(real + avail + 4 + 2 * n, r16(sh + avail + 4 + 2 * n));
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    w16(real + avail + 2, idx);
    guard.slots[i].virtio.queues[k].seen = idx;
    if count > 0 {
        let (bar, off) = q.notify;
        let va = reg_va(i, bar, off, 2).ok_or(Refused(Denied::Field, off))?;
        let mmio = table().windows[i].class.load(Relaxed) == g::VIRTIO_MMIO;
        write_reg(va, if mmio { 4 } else { 2 }, k as u64);
    }
    Ok(count as u64)
}
