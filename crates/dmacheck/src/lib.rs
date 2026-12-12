//! The checks behind `dmaguard` (ADR-51): whether a descriptor, command or register value a
//! driver asks for can make its device DMA outside what the driver owns. Pure functions over
//! what `dmaguard` already copied out of the driver's reach; proven with Kani.
//!
//! A driver owns its **data zone** (buffers): any buffer address must lie inside it. Every
//! structure a device reads addresses from is a **control object** (`Object`) that `dmaguard`
//! made in the driver's control zone, which the driver cannot write: a structure address must
//! be the start of (or, where the hardware allows, inside) an object of the right kind.
#![no_std]

pub const PAGE: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// A buffer outside the driver's data zone.
    Buffer,
    /// A structure address that is not a control object of the right kind.
    Object,
    /// An opcode, TRB type or flag not on the allowlist.
    Kind,
    /// A field outside its allowed values.
    Field,
    /// ADR-59: the device itself reached outside its zones; the SMMU blocked it.
    Iommu,
}

pub type Result<T = ()> = core::result::Result<T, Denied>;

/// Physical memory `[start, start + len)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub len: u64,
}

impl Range {
    /// Whether `[pa, pa + len)` lies inside, without overflow.
    pub fn holds(&self, pa: u64, len: u64) -> bool {
        match pa.checked_sub(self.start) {
            Some(off) => off <= self.len && len <= self.len - off,
            None => false,
        }
    }
}

/// A structure `dmaguard` made for a driver in its control zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    pub kind: u8,
    pub pa: u64,
    pub len: u64,
}

/// What one driver owns.
pub struct Zones<'a> {
    pub data: Range,
    pub objects: &'a [Object],
}

impl Zones<'_> {
    /// A buffer the device may read or write.
    pub fn buffer(&self, pa: u64, len: u64) -> Result {
        if self.data.holds(pa, len) {
            Ok(())
        } else {
            Err(Denied::Buffer)
        }
    }

    /// A page-aligned buffer page.
    fn page(&self, pa: u64) -> Result {
        if !pa.is_multiple_of(PAGE) {
            return Err(Denied::Buffer);
        }
        self.buffer(pa, PAGE)
    }

    /// The object of `kind` that starts at `pa`.
    pub fn start_of(&self, pa: u64, kind: u8) -> Result<&Object> {
        self.objects
            .iter()
            .find(|o| o.kind == kind && o.pa == pa)
            .ok_or(Denied::Object)
    }

    /// The object of `kind` that holds `[pa, pa + len)`.
    pub fn inside(&self, pa: u64, len: u64, kind: u8) -> Result<&Object> {
        self.objects
            .iter()
            .find(|o| {
                o.kind == kind
                    && Range {
                        start: o.pa,
                        len: o.len,
                    }
                    .holds(pa, len)
            })
            .ok_or(Denied::Object)
    }
}

fn zero(v: u64) -> Result {
    if v == 0 { Ok(()) } else { Err(Denied::Field) }
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    le32(b, at) as u64 | (le32(b, at + 4) as u64) << 32
}

/// Split virtqueues (virtio 1.x, PCI and MMIO transports).
pub mod virtio {
    use super::*;

    pub const DESC: u8 = 1;
    pub const AVAIL: u8 = 2;
    pub const USED: u8 = 3;

    pub const NEXT: u16 = 1;
    pub const WRITE: u16 = 2;

    /// A descriptor (address, length, flags, next) of a queue of `size` entries. Indirect
    /// tables are refused: they would be structures in the data zone.
    pub fn desc(d: &[u8; 16], size: u16, z: &Zones) -> Result {
        let (addr, len, flags, next) = (le64(d, 0), le32(d, 8), le16(d, 12), le16(d, 14));
        if flags & !(NEXT | WRITE) != 0 {
            return Err(Denied::Kind);
        }
        if flags & NEXT != 0 && next >= size {
            return Err(Denied::Field);
        }
        z.buffer(addr, len as u64)
    }

    /// An available-ring entry: the head of a chain.
    pub fn avail(head: u16, size: u16) -> Result {
        if head < size {
            Ok(())
        } else {
            Err(Denied::Field)
        }
    }
}

/// NVMe submission entries (PRPs only, no SGLs, no metadata pointer).
pub mod nvme {
    use super::*;

    pub const SQ: u8 = 10;
    pub const CQ: u8 = 11;
    pub const IDENTIFY: u8 = 12;
    /// One `LIST`-entry PRP list per command id.
    pub const PRP_LISTS: u8 = 13;

    pub const MAX_IO: u64 = 64 << 10;
    /// Entries of one command's PRP list (`MAX_IO` needs 15).
    pub const LIST: usize = 16;

    fn prp(cmd: &[u32; 16], i: usize) -> u64 {
        cmd[6 + 2 * i] as u64 | (cmd[7 + 2 * i] as u64) << 32
    }

    /// No fused commands, PRPs (not SGLs), no metadata pointer.
    fn plain(cmd: &[u32; 16]) -> Result {
        if cmd[0] & (0x3 << 8 | 0x3 << 14) != 0 || cmd[4] != 0 || cmd[5] != 0 {
            return Err(Denied::Field);
        }
        Ok(())
    }

    /// An admin command: what `drivers/nvme` sends (Identify, create and delete an I/O queue).
    pub fn admin(cmd: &[u32; 16], z: &Zones) -> Result {
        plain(cmd)?;
        let (p1, p2) = (prp(cmd, 0), prp(cmd, 1));
        match cmd[0] & 0xff {
            // Identify: 4 KiB into an identify page.
            0x06 => z.start_of(p1, IDENTIFY).map(|_| ()).and(zero(p2)),
            op @ (0x05 | 0x01) => {
                let (kind, entry) = if op == 0x05 { (CQ, 16) } else { (SQ, 64) };
                if cmd[11] & 1 == 0 {
                    return Err(Denied::Field); // not physically contiguous: p1 is a list
                }
                let o = z.start_of(p1, kind)?;
                if ((cmd[10] >> 16) as u64 + 1) * entry > o.len {
                    return Err(Denied::Field);
                }
                zero(p2)
            }
            0x00 | 0x04 => zero(p1).and(zero(p2)),
            _ => Err(Denied::Kind),
        }
    }

    /// An I/O command (flush, write, read) with `2^lbads`-byte blocks, and the PRP list the
    /// caller copied for its command id: how many list entries the device will read. A list
    /// must be this command id's in `lists`.
    pub fn io(
        cmd: &[u32; 16],
        list: &[u64; LIST],
        lists: &Object,
        lbads: u8,
        z: &Zones,
    ) -> Result<usize> {
        plain(cmd)?;
        let (p1, p2) = (prp(cmd, 0), prp(cmd, 1));
        match cmd[0] & 0xff {
            0x00 => zero(p1).and(zero(p2)).map(|()| 0),
            0x01 | 0x02 => {
                if !(9..=12).contains(&lbads) {
                    return Err(Denied::Field);
                }
                let bytes = ((cmd[12] & 0xffff) as u64 + 1) << lbads;
                if bytes > MAX_IO {
                    return Err(Denied::Field);
                }
                z.page(p1)?;
                // Shifts, not divisions: cheap for the prover (bytes <= 64 KiB).
                match (bytes + PAGE - 1) >> 12 {
                    1 => zero(p2).map(|()| 0),
                    2 => z.page(p2).map(|()| 0),
                    n => {
                        let at = ((cmd[0] >> 16) as u64) << 7; // LIST entries of 8 bytes
                        if lists.kind != PRP_LISTS
                            || at + LIST as u64 * 8 > lists.len
                            || lists.pa.checked_add(at) != Some(p2)
                        {
                            return Err(Denied::Object);
                        }
                        let n = n as usize - 1;
                        for &e in &list[..n] {
                            z.page(e)?;
                        }
                        Ok(n)
                    }
                }
            }
            _ => Err(Denied::Kind),
        }
    }
}

/// xHCI rings and contexts (no streams, no isochronous transfers).
pub mod xhci {
    use super::*;

    pub const COMMAND_RING: u8 = 20;
    pub const TRANSFER_RING: u8 = 21;
    pub const EVENT_RING: u8 = 22;
    pub const INPUT_CONTEXT: u8 = 23;
    pub const OUTPUT_CONTEXT: u8 = 24;
    pub const DCBAA: u8 = 25;
    pub const ERST: u8 = 26;
    pub const SCRATCH: u8 = 27;
    /// A scratchpad page: listed by the `SCRATCH` array, never named by a register or TRB.
    pub const SCRATCH_PAGE: u8 = 28;

    const NORMAL: u32 = 1;
    const SETUP: u32 = 2;
    const DATA: u32 = 3;
    const STATUS: u32 = 4;
    const LINK: u32 = 6;
    const EVENT_DATA: u32 = 7;
    const NOOP: u32 = 8;
    const ENABLE_SLOT: u32 = 9;
    const DISABLE_SLOT: u32 = 10;
    const ADDRESS_DEVICE: u32 = 11;
    const CONFIGURE_EP: u32 = 12;
    const EVALUATE_CONTEXT: u32 = 13;
    const RESET_EP: u32 = 14;
    const STOP_EP: u32 = 15;
    const SET_TR_DEQUEUE: u32 = 16;
    const NOOP_COMMAND: u32 = 23;

    /// Immediate data: the parameter holds the bytes, not their address.
    const IDT: u32 = 1 << 6;
    /// Configure Endpoint's "deconfigure": no input context.
    const DC: u32 = 1 << 9;

    fn fields(t: &[u8; 16]) -> (u64, u32, u32) {
        (le64(t, 0), le32(t, 8), le32(t, 12))
    }

    fn link(param: u64, ring: &Object) -> Result {
        if param == ring.pa {
            Ok(())
        } else {
            Err(Denied::Object)
        }
    }

    /// A TRB written into transfer ring `ring`. A link TRB goes back to the ring's start.
    pub fn transfer(t: &[u8; 16], ring: &Object, z: &Zones) -> Result {
        let (param, status, control) = fields(t);
        let len = status & 0x1_ffff;
        match control >> 10 & 0x3f {
            NORMAL | DATA if control & IDT != 0 => {
                if len <= 8 {
                    Ok(())
                } else {
                    Err(Denied::Field)
                }
            }
            NORMAL | DATA => z.buffer(param, len as u64),
            SETUP if control & IDT != 0 && len == 8 => Ok(()),
            // Event data is copied into the event, never used as an address.
            STATUS | EVENT_DATA | NOOP => Ok(()),
            LINK => link(param, ring),
            _ => Err(Denied::Kind),
        }
    }

    /// A TRB written into command ring `ring`: the input context it names, which the caller
    /// must copy and pass through [`input_context`] before the controller can see the TRB.
    pub fn command(t: &[u8; 16], ring: &Object, z: &Zones) -> Result<Option<u64>> {
        let (param, _, control) = fields(t);
        match control >> 10 & 0x3f {
            ENABLE_SLOT | DISABLE_SLOT | RESET_EP | STOP_EP | NOOP_COMMAND => Ok(None),
            CONFIGURE_EP if control & DC != 0 => Ok(None),
            ADDRESS_DEVICE | CONFIGURE_EP | EVALUATE_CONTEXT => {
                z.start_of(param, INPUT_CONTEXT).map(|_| Some(param))
            }
            // Stream context type 0 (no streams); the cycle bit is free.
            SET_TR_DEQUEUE if param & 0xe == 0 => {
                z.inside(param & !0xf, 16, TRANSFER_RING).map(|_| None)
            }
            LINK => link(param, ring).map(|()| None),
            _ => Err(Denied::Kind),
        }
    }

    /// An input context (control, slot, then endpoint contexts 1 to 31) of `csz`-byte contexts:
    /// each endpoint it adds dequeues from a transfer ring, without streams.
    pub fn input_context(c: &[u8], csz: usize, z: &Zones) -> Result {
        if csz != 32 && csz != 64 || c.len() < 33 * csz {
            return Err(Denied::Field);
        }
        let add = le32(c, 4);
        for dci in 1..=31 {
            if add & (1 << dci) == 0 {
                continue;
            }
            let e = (dci + 1) * csz;
            // MaxPStreams and LSA: a stream context array would be a structure address.
            if le32(c, e) & 0x1f << 10 != 0 || le32(c, e) & 1 << 15 != 0 {
                return Err(Denied::Field);
            }
            let dequeue = le64(c, e + 8);
            if dequeue & 0xe != 0 {
                return Err(Denied::Field);
            }
            z.inside(dequeue & !0xf, 16, TRANSFER_RING)?;
        }
        Ok(())
    }

    /// Device context base address array entry `slot` (entry 0: the scratchpad array).
    pub fn dcbaa(slot: usize, v: u64, z: &Zones) -> Result {
        let kind = if slot == 0 { SCRATCH } else { OUTPUT_CONTEXT };
        if v == 0 {
            return Ok(());
        }
        z.start_of(v, kind).map(|_| ())
    }

    /// The command ring control register: the ring's start, with the cycle bit.
    pub fn crcr(v: u64, z: &Zones) -> Result {
        if v & 0x3e != 0 {
            return Err(Denied::Field); // stop, abort: written alone, never with a pointer
        }
        z.start_of(v & !0x3f, COMMAND_RING).map(|_| ())
    }

    /// The event ring dequeue pointer: inside the event ring, with its two flags.
    pub fn erdp(v: u64, z: &Zones) -> Result {
        z.inside(v & !0xf, 16, EVENT_RING).map(|_| ())
    }
}

/// QEMU's fw-cfg DMA interface.
pub mod fwcfg {
    use super::*;

    /// `dmaguard`'s own page for an access record and the data it carries.
    pub const SCRATCH: u8 = 30;

    const ERROR: u32 = 1;
    const SKIP: u32 = 4;
    const READ: u32 = 2;
    const SELECT: u32 = 8;
    const WRITE: u32 = 16;

    /// An access record (control, length, address): read, write or skip, its buffer in the
    /// data zone.
    pub fn access(control: u32, len: u32, addr: u64, z: &Zones) -> Result {
        let op = control & 0xffff;
        if op & ERROR != 0 || op & !(READ | SKIP | SELECT | WRITE) != 0 {
            return Err(Denied::Kind);
        }
        if op & (READ | WRITE) == 0 {
            return Ok(());
        }
        z.buffer(addr, len as u64)
    }
}

/// Intel gigabit cards (82574L `e1000e`, 82576 `igb`): queue 0, whose rings are control objects.
/// A receive descriptor (legacy, or the 82576's advanced one-buffer) is a buffer address the card
/// writes up to the receive buffer size (`RCTL`, `SRRCTL`); a transmit descriptor (legacy) an
/// address and length it reads.
pub mod e1000 {
    use super::*;

    pub const RX_RING: u8 = 40;
    pub const TX_RING: u8 = 41;
    /// The one receive buffer size allowed: what `RCTL` gives with BSIZE 0, no BSEX, no FLXBUF.
    pub const RX_BUF: u64 = 2048;
    /// Transmit command: an extended (context or data) descriptor; only legacy ones are allowed.
    pub const DEXT: u8 = 1 << 5;
    /// `RCTL` fields that change the buffer size or descriptor layout: DTYP, BSIZE, BSEX, FLXBUF.
    const RCTL_FIXED: u32 = 3 << 10 | 3 << 16 | 1 << 25 | 0xf << 27;

    /// An `RCTL` value: 2048-byte buffers, legacy descriptors.
    pub fn rctl(v: u32) -> Result {
        if v & RCTL_FIXED == 0 {
            Ok(())
        } else {
            Err(Denied::Field)
        }
    }

    /// An 82576 `SRRCTL` value: one buffer per descriptor (legacy or advanced one-buffer, so the
    /// card reads only the first address), of 2048 bytes (BSIZEPKT 2) or `RCTL`'s (0).
    pub fn srrctl(v: u32) -> Result {
        if v >> 25 & 7 <= 1 && matches!(v & 0x7f, 0 | 2) {
            Ok(())
        } else {
            Err(Denied::Field)
        }
    }

    /// A ring's base and length registers, checked when the ring is enabled: an object of
    /// `kind` starting at `pa` and holding `len` bytes, a whole number of 128-byte blocks.
    /// Returns its entries.
    pub fn ring(pa: u64, len: u32, kind: u8, z: &Zones) -> Result<u32> {
        let o = z.start_of(pa, kind)?;
        if len == 0 || !len.is_multiple_of(128) || len as u64 > o.len {
            return Err(Denied::Field);
        }
        Ok(len / 16)
    }

    /// A legacy receive descriptor: the card writes up to `RX_BUF` bytes at its address.
    pub fn rx(d: &[u8; 16], z: &Zones) -> Result {
        z.buffer(le64(d, 0), RX_BUF)
    }

    /// A legacy transmit descriptor (address, length, CSO, command, ...): the card reads
    /// `length` bytes at its address.
    pub fn tx(d: &[u8; 16], z: &Zones) -> Result {
        if d[11] & DEXT != 0 {
            return Err(Denied::Kind);
        }
        z.buffer(le64(d, 0), le16(d, 8) as u64)
    }
}

/// SD host controllers: ADMA2 with 32-bit addresses. The controller reads its
/// descriptor table from `ADMASYSADDR`, which may only name the table `dmaguard` made.
pub mod sdhci {
    use super::*;

    pub const ADMA_TABLE: u8 = 50;
    /// Entries in the table (a page of 8-byte descriptors).
    pub const ENTRIES: usize = 512;
    pub const VALID: u8 = 1 << 0;
    pub const END: u8 = 1 << 1;
    /// The action field (bits 4 and 5): 0b10 transfers data; 0b11 would link to another table
    /// anywhere, 0b01 is ADMA1's.
    pub const ACT: u8 = 3 << 4;
    pub const TRAN: u8 = 2 << 4;
    /// `HOSTCTL`'s DMA select (bits 3 and 4) for ADMA2 with 32-bit addresses.
    pub const DMA_SELECT: u8 = 3 << 3;
    pub const ADMA2_32: u8 = 2 << 3;

    /// An ADMA2 descriptor (attributes, reserved, length, address): data moved between the
    /// card and `length` bytes at its address (0 means 65,536; the controller ignores the low
    /// two bits of the address). Only the last descriptor of a table may end it, and it must.
    pub fn entry(d: &[u8; 8], last: bool, z: &Zones) -> Result {
        let attr = d[0] & 0x7f;
        if attr & VALID == 0 || attr & ACT != TRAN || (attr & END != 0) != last {
            return Err(Denied::Kind);
        }
        let len = match le16(d, 2) {
            0 => 1 << 16,
            n => n as u64,
        };
        z.buffer(le32(d, 4) as u64 & !3, len)
    }
}

/// ADR-59: an SMMUv3's stage-2 tables for one device: an identity map (device
/// address = physical address) of exactly the pages of its zones, nothing else. 4 KiB granule,
/// 39-bit input addresses, starting at level 1 (one 512-entry root table); 2 MiB blocks where a
/// zone covers one whole, 4 KiB pages elsewhere.
pub mod smmu {
    use super::{PAGE, Range};

    pub const ENTRIES: usize = 512;
    /// Input address bits (`VTCR.T0SZ` = 64 - 39, `SL0` = level 1).
    pub const IPA_BITS: u32 = 39;
    const BLOCK: u64 = 2 << 20;
    const VALID: u64 = 1;
    /// Table (levels 1, 2) and page (level 3) descriptors; a level-2 block has bit 1 clear.
    const TABLE: u64 = 0b11;
    const ADDR: u64 = 0x0000_ffff_ffff_f000;
    /// Normal write-back memory (`MemAttr` 0b1111), read-write (`S2AP` 0b11), inner shareable,
    /// access flag set.
    const ATTRS: u64 = 0b1111 << 2 | 0b11 << 6 | 0b11 << 8 | 1 << 10;

    pub type Tables = [[u64; ENTRIES]];

    /// Fills `tables` (table `k` at physical `base + k * PAGE`; table 0 is the root) with the
    /// map of `zones`, whose starts must be page aligned (a length is rounded up to a page).
    /// Returns the number of tables used; `None` if a zone is unaligned, beyond the input range,
    /// or needs more tables than given.
    pub fn build(zones: &[Range], tables: &mut Tables, base: u64) -> Option<usize> {
        if tables.is_empty() {
            return None;
        }
        for t in tables.iter_mut() {
            *t = [0; ENTRIES];
        }
        let mut used = 1;
        for z in zones.iter().filter(|z| z.len != 0) {
            let end = z.start.checked_add(z.len)?.next_multiple_of(PAGE);
            if z.start % PAGE != 0 || end > 1 << IPA_BITS {
                return None;
            }
            let mut at = z.start;
            while at < end {
                let l1 = (at >> 30) as usize % ENTRIES;
                let l2t = next(tables, 0, l1, base, &mut used)?;
                let l2 = (at >> 21) as usize % ENTRIES;
                if at % BLOCK == 0 && end - at >= BLOCK && tables[l2t][l2] == 0 {
                    tables[l2t][l2] = at | ATTRS | VALID;
                    at += BLOCK;
                    continue;
                }
                if tables[l2t][l2] & TABLE == VALID {
                    // Inside a block already mapped (zones that touch): nothing to add.
                    at = (at | (BLOCK - 1)) + 1;
                    continue;
                }
                let l3t = next(tables, l2t, l2, base, &mut used)?;
                tables[l3t][(at >> 12) as usize % ENTRIES] = at | ATTRS | TABLE;
                at += PAGE;
            }
        }
        Some(used)
    }

    /// The table entry `i` of table `t` points to, made (zeroed) when there is none yet.
    fn next(tables: &mut Tables, t: usize, i: usize, base: u64, used: &mut usize) -> Option<usize> {
        let e = tables[t][i];
        if e != 0 {
            return Some(((e & ADDR) - base) as usize / PAGE as usize);
        }
        let k = *used;
        if k >= tables.len() {
            return None;
        }
        *used += 1;
        tables[t][i] = (base + k as u64 * PAGE) | TABLE;
        Some(k)
    }

    /// Where the device's address `ipa` goes, as the SMMU walks the tables (`None`: a fault).
    pub fn translate(tables: &Tables, base: u64, ipa: u64) -> Option<u64> {
        if ipa >> IPA_BITS != 0 {
            return None;
        }
        let at = |e: u64| (e & ADDR).checked_sub(base).map(|o| (o / PAGE) as usize);
        let e1 = tables[0][(ipa >> 30) as usize % ENTRIES];
        if e1 & TABLE != TABLE {
            return None;
        }
        let e2 = tables.get(at(e1)?)?[(ipa >> 21) as usize % ENTRIES];
        match e2 & TABLE {
            VALID => return Some((e2 & ADDR & !(BLOCK - 1)) | ipa & (BLOCK - 1)),
            TABLE => {}
            _ => return None,
        }
        let e3 = tables.get(at(e2)?)?[(ipa >> 12) as usize % ENTRIES];
        (e3 & TABLE == TABLE).then_some((e3 & ADDR) | ipa & (PAGE - 1))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        extern crate std;
        use std::vec;

        const BASE: u64 = 0x4f00_0000;

        fn zone(start: u64, len: u64) -> Range {
            Range { start, len }
        }

        #[test]
        fn maps_exactly_the_zones() {
            let zones = [
                zone(0x4800_0000, 0x4_0000),  // a control zone: pages
                zone(0x4a00_0000, 0x60_0000), // 3 whole 2 MiB blocks
                zone(0x4b01_0000, 0x21_0000), // unaligned: pages across a block boundary
                zone(0x4c00_0000, 0x1_0001),  // a length rounded up to the next page
                zone(0x4d1f_f000, 0x20_2000), // a page, a block, a page
            ];
            let mut tables = vec![[0u64; ENTRIES]; 16];
            let used = build(&zones, &mut tables, BASE).unwrap();
            assert!(used <= tables.len());
            let mapped = |pa: u64| {
                zones
                    .iter()
                    .any(|z| pa >= z.start && pa < (z.start + z.len).next_multiple_of(PAGE))
            };
            // Every page of 256 MiB of RAM, and a few out of the input range.
            for pa in (0x4000_0000..0x5000_0000).step_by(PAGE as usize) {
                let t = translate(&tables, BASE, pa + 8);
                assert_eq!(t, mapped(pa).then_some(pa + 8), "{pa:#x}");
            }
            assert_eq!(translate(&tables, BASE, 1 << IPA_BITS), None);
            assert_eq!(translate(&tables, BASE, 0), None);
        }

        #[test]
        fn refuses_what_it_cannot_map() {
            let mut tables = vec![[0u64; ENTRIES]; 2];
            // Root, a level-2 table, then a level-3 table that does not fit.
            assert!(build(&[zone(0x4800_0000, 0x1000)], &mut tables, BASE).is_none());
            let mut tables = vec![[0u64; ENTRIES]; 8];
            assert!(build(&[zone(0x4800_0800, 0x1000)], &mut tables, BASE).is_none());
            assert!(build(&[zone(1 << IPA_BITS, 0x1000)], &mut tables, BASE).is_none());
            assert!(build(&[zone(u64::MAX - 0xfff, 0x2000)], &mut tables, BASE).is_none());
            // Nothing to map: only the root, and every address faults.
            assert_eq!(build(&[zone(0x4800_0000, 0)], &mut tables, BASE), Some(1));
            assert_eq!(translate(&tables, BASE, 0x4800_0000), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: Range = Range {
        start: 0x4000_0000,
        len: 0x10_0000,
    };

    fn zones(objects: &[Object]) -> Zones<'_> {
        Zones {
            data: DATA,
            objects,
        }
    }

    fn desc(addr: u64, len: u32, flags: u16, next: u16) -> [u8; 16] {
        let mut d = [0; 16];
        d[..8].copy_from_slice(&addr.to_le_bytes());
        d[8..12].copy_from_slice(&len.to_le_bytes());
        d[12..14].copy_from_slice(&flags.to_le_bytes());
        d[14..].copy_from_slice(&next.to_le_bytes());
        d
    }

    #[test]
    fn sdhci_descriptors() {
        let z = zones(&[]);
        let d = |attr: u8, len: u16, pa: u64| {
            let mut d = [0u8; 8];
            d[0] = attr;
            d[2..4].copy_from_slice(&len.to_le_bytes());
            d[4..8].copy_from_slice(&(pa as u32).to_le_bytes());
            d
        };
        let tran = sdhci::VALID | sdhci::TRAN;
        assert_eq!(sdhci::entry(&d(tran, 4096, DATA.start), false, &z), Ok(()));
        assert_eq!(
            sdhci::entry(&d(tran | sdhci::END, 4096, DATA.start), true, &z),
            Ok(())
        );
        // The end only on the last, and always there.
        assert_eq!(
            sdhci::entry(&d(tran, 4096, DATA.start), true, &z),
            Err(Denied::Kind)
        );
        assert_eq!(
            sdhci::entry(&d(tran | sdhci::END, 4096, DATA.start), false, &z),
            Err(Denied::Kind)
        );
        // A link to another table, an invalid or ADMA1 descriptor.
        assert_eq!(
            sdhci::entry(&d(sdhci::VALID | sdhci::ACT, 0, DATA.start), false, &z),
            Err(Denied::Kind)
        );
        assert_eq!(
            sdhci::entry(&d(sdhci::TRAN, 4096, DATA.start), false, &z),
            Err(Denied::Kind)
        );
        assert_eq!(
            sdhci::entry(&d(sdhci::VALID | 1 << 4, 4096, DATA.start), false, &z),
            Err(Denied::Kind)
        );
        // Length 0 is 64 KiB: past the zone's end from its last page.
        let last_page = DATA.start + DATA.len - 4096;
        assert_eq!(sdhci::entry(&d(tran, 4096, last_page), false, &z), Ok(()));
        assert_eq!(
            sdhci::entry(&d(tran, 0, last_page), false, &z),
            Err(Denied::Buffer)
        );
        assert_eq!(
            sdhci::entry(&d(tran, 512, DATA.start - 512), false, &z),
            Err(Denied::Buffer)
        );
    }

    #[test]
    fn e1000_descriptors_and_rings() {
        let ring = Object {
            kind: e1000::RX_RING,
            pa: 0x8000_0000,
            len: 4096,
        };
        let z = zones(core::slice::from_ref(&ring));
        let mut d = [0u8; 16];
        d[..8].copy_from_slice(&DATA.start.to_le_bytes());
        assert_eq!(e1000::rx(&d, &z), Ok(()));
        d[..8].copy_from_slice(&(DATA.start + DATA.len - 1024).to_le_bytes());
        assert_eq!(e1000::rx(&d, &z), Err(Denied::Buffer));
        d[8..10].copy_from_slice(&1024u16.to_le_bytes());
        assert_eq!(e1000::tx(&d, &z), Ok(()));
        d[11] = e1000::DEXT;
        assert_eq!(e1000::tx(&d, &z), Err(Denied::Kind));
        assert_eq!(e1000::ring(ring.pa, 1024, e1000::RX_RING, &z), Ok(64));
        assert_eq!(
            e1000::ring(ring.pa, 8192, e1000::RX_RING, &z),
            Err(Denied::Field)
        );
        assert_eq!(
            e1000::ring(ring.pa, 100, e1000::RX_RING, &z),
            Err(Denied::Field)
        );
        assert_eq!(
            e1000::ring(ring.pa, 1024, e1000::TX_RING, &z),
            Err(Denied::Object)
        );
        assert_eq!(e1000::rctl(1 << 1 | 1 << 15 | 1 << 26), Ok(()));
        assert_eq!(e1000::rctl(1 << 1 | 1 << 16), Err(Denied::Field));
        assert_eq!(e1000::rctl(1 << 27), Err(Denied::Field));
        assert_eq!(e1000::srrctl(1 << 25 | 2), Ok(()));
        assert_eq!(e1000::srrctl(2 << 25 | 2), Err(Denied::Field));
        assert_eq!(e1000::srrctl(1 << 25 | 4), Err(Denied::Field));
    }

    #[test]
    fn ranges() {
        assert!(DATA.holds(DATA.start, DATA.len));
        assert!(!DATA.holds(DATA.start, DATA.len + 1));
        assert!(!DATA.holds(DATA.start - 1, 1));
        assert!(!DATA.holds(u64::MAX, 2));
        assert!(DATA.holds(DATA.start + DATA.len, 0));
    }

    #[test]
    fn virtio_descriptors() {
        let z = zones(&[]);
        assert_eq!(virtio::desc(&desc(DATA.start, 1536, 2, 0), 64, &z), Ok(()));
        assert_eq!(
            virtio::desc(&desc(0x1000, 16, 0, 0), 64, &z),
            Err(Denied::Buffer)
        );
        assert_eq!(
            virtio::desc(&desc(DATA.start, 16, 4, 0), 64, &z),
            Err(Denied::Kind)
        );
        assert_eq!(
            virtio::desc(&desc(DATA.start, 16, 1, 64), 64, &z),
            Err(Denied::Field)
        );
    }

    #[test]
    fn nvme_io() {
        let lists = Object {
            kind: nvme::PRP_LISTS,
            pa: 0x9000_0000,
            len: PAGE,
        };
        let objects = [lists];
        let z = zones(&objects);
        let mut cmd = [0u32; 16];
        cmd[0] = 0x02 | 3 << 16;
        cmd[6] = DATA.start as u32;
        cmd[12] = 127; // 128 blocks of 512: 64 KiB, 16 pages
        let p2 = lists.pa + 3 * 128;
        (cmd[8], cmd[9]) = (p2 as u32, (p2 >> 32) as u32);
        let mut list = [DATA.start + PAGE; nvme::LIST];
        assert_eq!(nvme::io(&cmd, &list, &lists, 9, &z), Ok(15));
        list[14] = 0x1000;
        assert_eq!(nvme::io(&cmd, &list, &lists, 9, &z), Err(Denied::Buffer));
        list[14] = DATA.start;
        cmd[8] = (lists.pa + 128) as u32; // another command's list
        assert_eq!(nvme::io(&cmd, &list, &lists, 9, &z), Err(Denied::Object));
        cmd[12] = 128; // past 64 KiB
        assert_eq!(nvme::io(&cmd, &list, &lists, 9, &z), Err(Denied::Field));
    }

    #[test]
    fn xhci_trbs() {
        let ring = Object {
            kind: xhci::TRANSFER_RING,
            pa: 0x9000_0000,
            len: PAGE,
        };
        let input = Object {
            kind: xhci::INPUT_CONTEXT,
            pa: 0x9000_1000,
            len: PAGE,
        };
        let objects = [ring, input];
        let z = zones(&objects);
        let trb = |param: u64, status: u32, control: u32| {
            let mut t = [0; 16];
            t[..8].copy_from_slice(&param.to_le_bytes());
            t[8..12].copy_from_slice(&status.to_le_bytes());
            t[12..].copy_from_slice(&control.to_le_bytes());
            t
        };
        assert_eq!(
            xhci::transfer(&trb(DATA.start, 8, 1 << 10), &ring, &z),
            Ok(())
        );
        assert_eq!(
            xhci::transfer(&trb(0x1000, 8, 1 << 10), &ring, &z),
            Err(Denied::Buffer)
        );
        assert_eq!(xhci::transfer(&trb(ring.pa, 0, 6 << 10), &ring, &z), Ok(()));
        assert_eq!(
            xhci::transfer(&trb(DATA.start, 0, 6 << 10), &ring, &z),
            Err(Denied::Object)
        );
        assert_eq!(
            xhci::command(&trb(input.pa, 0, 11 << 10), &ring, &z),
            Ok(Some(input.pa))
        );
        assert_eq!(
            xhci::command(&trb(DATA.start, 0, 11 << 10), &ring, &z),
            Err(Denied::Object)
        );
        let mut ctx = [0u8; 33 * 32];
        ctx[4] = 0b11; // slot and endpoint 0
        ctx[2 * 32 + 8..2 * 32 + 16].copy_from_slice(&(ring.pa | 1).to_le_bytes());
        assert_eq!(xhci::input_context(&ctx, 32, &z), Ok(()));
        ctx[2 * 32 + 8..2 * 32 + 16].copy_from_slice(&(DATA.start | 1).to_le_bytes());
        assert_eq!(xhci::input_context(&ctx, 32, &z), Err(Denied::Object));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    fn any_object() -> Object {
        Object {
            kind: kani::any(),
            pa: kani::any(),
            len: kani::any(),
        }
    }

    #[kani::proof]
    fn virtio_desc_stays_in_data() {
        let objects = [any_object()];
        let z = Zones {
            data: Range {
                start: kani::any(),
                len: kani::any(),
            },
            objects: &objects,
        };
        let d: [u8; 16] = kani::any();
        if virtio::desc(&d, kani::any(), &z).is_ok() {
            assert!(z.data.holds(le64(&d, 0), le32(&d, 8) as u64));
            assert!(le16(&d, 12) & 4 == 0);
        }
    }

    #[kani::proof]
    #[kani::unwind(17)]
    fn nvme_io_stays_in_data() {
        let lists = any_object();
        let objects = [lists];
        let z = Zones {
            data: Range {
                start: kani::any(),
                len: kani::any(),
            },
            objects: &objects,
        };
        let cmd: [u32; 16] = kani::any();
        let list: [u64; nvme::LIST] = kani::any();
        let lbads: u8 = kani::any();
        if let Ok(n) = nvme::io(&cmd, &list, &lists, lbads, &z) {
            let p1 = cmd[6] as u64 | (cmd[7] as u64) << 32;
            let p2 = cmd[8] as u64 | (cmd[9] as u64) << 32;
            // No metadata pointer, PRPs only.
            assert!(cmd[4] == 0 && cmd[5] == 0 && cmd[0] >> 14 & 3 == 0);
            if cmd[0] & 0xff != 0 {
                let bytes = ((cmd[12] & 0xffff) as u64 + 1) << lbads;
                assert!(bytes <= nvme::MAX_IO);
                assert!(z.data.holds(p1, PAGE.min(bytes)));
                if bytes > 2 * PAGE {
                    // The device reads n entries of this command's list, each a data page.
                    assert!(p2 >= lists.pa && p2 - lists.pa + 128 <= lists.len);
                    assert!(n as u64 == ((bytes + PAGE - 1) >> 12) - 1 && n < nvme::LIST);
                    for &e in &list[..n] {
                        assert!(z.data.holds(e, PAGE));
                    }
                } else if bytes > PAGE {
                    assert!(z.data.holds(p2, PAGE));
                }
            }
        }
    }

    #[kani::proof]
    fn xhci_transfer_stays_in_data() {
        let ring = any_object();
        let objects = [ring];
        let z = Zones {
            data: Range {
                start: kani::any(),
                len: kani::any(),
            },
            objects: &objects,
        };
        let t: [u8; 16] = kani::any();
        if xhci::transfer(&t, &ring, &z).is_ok() {
            let (param, status, control) = (le64(&t, 0), le32(&t, 8), le32(&t, 12));
            match control >> 10 & 0x3f {
                1 | 3 if control & 1 << 6 == 0 => {
                    assert!(z.data.holds(param, (status & 0x1_ffff) as u64))
                }
                6 => assert!(param == ring.pa),
                k => assert!(matches!(k, 1..=4 | 7 | 8)),
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(33)]
    fn xhci_input_context_dequeues_from_rings() {
        let objects = [any_object()];
        let z = Zones {
            data: Range {
                start: kani::any(),
                len: kani::any(),
            },
            objects: &objects,
        };
        let c: [u8; 33 * 32] = kani::any();
        if xhci::input_context(&c, 32, &z).is_ok() {
            let dci: usize = kani::any();
            kani::assume((1..=31).contains(&dci) && le32(&c, 4) & 1 << dci != 0);
            let dequeue = le64(&c, (dci + 1) * 32 + 8) & !0xf;
            let o = objects[0];
            assert!(o.kind == xhci::TRANSFER_RING);
            assert!(
                Range {
                    start: o.pa,
                    len: o.len
                }
                .holds(dequeue, 16)
            );
        }
    }

    #[kani::proof]
    fn sdhci_descriptors_stay_in_data() {
        let z = Zones {
            data: Range {
                start: kani::any(),
                len: kani::any(),
            },
            objects: &[],
        };
        let d: [u8; 8] = kani::any();
        let last: bool = kani::any();
        if sdhci::entry(&d, last, &z).is_ok() {
            assert!(d[0] & sdhci::ACT == sdhci::TRAN);
            assert!((d[0] & sdhci::END != 0) == last);
            let len = if le16(&d, 2) == 0 {
                1 << 16
            } else {
                le16(&d, 2) as u64
            };
            assert!(z.data.holds(le32(&d, 4) as u64 & !3, len));
        }
    }

    #[kani::proof]
    fn e1000_descriptors_stay_in_data() {
        let ring = any_object();
        let objects = [ring];
        let z = Zones {
            data: Range {
                start: kani::any(),
                len: kani::any(),
            },
            objects: &objects,
        };
        let d: [u8; 16] = kani::any();
        if e1000::rx(&d, &z).is_ok() {
            assert!(z.data.holds(le64(&d, 0), e1000::RX_BUF));
        }
        if e1000::tx(&d, &z).is_ok() {
            assert!(d[11] & e1000::DEXT == 0);
            assert!(z.data.holds(le64(&d, 0), le16(&d, 8) as u64));
        }
        let srrctl: u32 = kani::any();
        if e1000::srrctl(srrctl).is_ok() {
            assert!(srrctl >> 25 & 7 <= 1 && srrctl & 0x7f <= 2 && srrctl & 0x7f != 1);
        }
        let (pa, len, kind) = (kani::any(), kani::any(), kani::any());
        if let Ok(n) = e1000::ring(pa, len, kind, &z) {
            assert!(ring.kind == kind && ring.pa == pa && len as u64 <= ring.len);
            assert!(n as u64 * 16 == len as u64);
        }
    }
}
