extern crate std;

use super::*;
use std::vec;
use std::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Obj {
    Untyped(usize),
    Small,
    Page,
    Large,
}

impl Obj {
    fn bits(self) -> usize {
        match self {
            Obj::Untyped(b) => b,
            Obj::Small => 4,
            Obj::Page => 12,
            Obj::Large => 21,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Cap {
    live: bool,
    untyped: bool,
    bits: usize,
    paddr: u64,
    parent: Option<Slot>,
    watermark: u64,
}

/// Models seL4 untyped semantics: watermark allocation, reset when childless, recursive revoke.
struct Mock {
    caps: Vec<Cap>,
}

impl Mock {
    fn revoke_rec(&mut self, slot: Slot) {
        for child in 0..self.caps.len() {
            if self.caps[child].live && self.caps[child].parent == Some(slot) {
                self.revoke_rec(child as Slot);
                self.caps[child] = Cap::default();
            }
        }
    }
}

impl Kernel for Mock {
    type Object = Obj;
    fn size_bits(obj: Obj) -> usize {
        obj.bits()
    }
    fn kind(obj: Obj) -> usize {
        match obj {
            Obj::Untyped(_) => 0,
            Obj::Small => 1,
            Obj::Page => 2,
            Obj::Large => 3,
        }
    }
    fn untyped(bits: usize) -> Obj {
        Obj::Untyped(bits)
    }
    fn retype(&mut self, ut: Slot, obj: Obj, dest: Slot) -> Result<(), u32> {
        let (u, d) = (ut as usize, dest as usize);
        assert!(
            self.caps[u].live && self.caps[u].untyped,
            "retype from non-untyped slot {u}"
        );
        assert!(!self.caps[d].live, "retype into occupied slot {d}");
        if !self.caps.iter().any(|c| c.live && c.parent == Some(ut)) {
            self.caps[u].watermark = 0;
        }
        let size = 1u64 << obj.bits();
        let start = self.caps[u].watermark.next_multiple_of(size);
        if start + size > 1 << self.caps[u].bits {
            return Err(10); // seL4_NotEnoughMemory
        }
        self.caps[u].watermark = start + size;
        let paddr = self.caps[u].paddr + start;
        let untyped = matches!(obj, Obj::Untyped(_));
        self.caps[d] = Cap {
            live: true,
            untyped,
            bits: obj.bits(),
            paddr,
            parent: Some(ut),
            watermark: 0,
        };
        Ok(())
    }
    fn revoke(&mut self, slot: Slot) -> Result<(), u32> {
        self.revoke_rec(slot);
        Ok(())
    }

    fn delete(&mut self, slot: Slot) -> Result<(), u32> {
        self.revoke_rec(slot);
        self.caps[slot as usize] = Cap::default();
        Ok(())
    }
}

/// Root untyped caps live in slots `0..untypeds.len()`, the remaining slots up to `slots` are free.
fn setup(slots: usize, untypeds: &[(u64, usize, bool)]) -> Allocator<'static, Mock> {
    let mut caps = vec![Cap::default(); slots];
    for (i, &(paddr, bits, _)) in untypeds.iter().enumerate() {
        caps[i] = Cap {
            live: true,
            untyped: true,
            bits,
            paddr,
            parent: None,
            watermark: 0,
        };
    }
    let meta = Vec::leak(vec![Meta::EMPTY; slots]);
    let mut a = Allocator::new(Mock { caps }, meta);
    a.add_free_slots(untypeds.len()..slots);
    for (i, &(paddr, bits, device)) in untypeds.iter().enumerate() {
        a.add_untyped(i as Slot, paddr, bits, device);
    }
    a
}

fn kernel_paddr(a: &mut Allocator<Mock>, slot: Slot) -> u64 {
    a.kernel().caps[slot as usize].paddr
}

#[test]
fn churn_returns_all_memory() {
    let mut a = setup(4096, &[(0x10_0000, 22, false), (0x80_0000, 23, false)]);
    let before = a.ram_free();
    let slots_before = a.slots_free();
    assert_eq!(before, (1 << 22) + (1 << 23));
    let mix = [Obj::Small, Obj::Page, Obj::Small, Obj::Large, Obj::Page];
    for _ in 0..10_000 {
        let slots: Vec<Slot> = mix.iter().map(|&o| a.alloc(1, o).unwrap()).collect();
        for &s in &slots {
            assert_eq!(
                a.paddr(s),
                Some(kernel_paddr(&mut a, s)),
                "allocator and kernel disagree on paddr"
            );
        }
        for s in slots {
            a.free(s).unwrap();
        }
        // Freed halves merge back: every slot a split took is free again.
        assert_eq!(a.slots_free(), slots_before, "slots leaked");
    }
    assert_eq!(a.ram_free(), before);
    assert_eq!(a.owner(1).used, 0);
    assert_eq!(a.owner(1).objects, 0);
    assert_eq!(a.kind_count(2), 0);
}

#[test]
fn pool_limit_and_exhaustion_return_errors() {
    let mut a = setup(256, &[(0x10_0000, 16, false)]);
    a.set_limit(1, 3 * 4096);
    for _ in 0..3 {
        a.alloc(1, Obj::Page).unwrap();
    }
    assert_eq!(a.alloc(1, Obj::Page), Err(Error::OutOfMemory));
    assert_eq!(a.owner(1).used, 3 * 4096);

    let mut pages = 0;
    while a.alloc(2, Obj::Page).is_ok() {
        pages += 1;
    }
    assert_eq!(pages, 16 - 3, "a 64 KiB untyped holds 16 pages");
    assert_eq!(a.ram_free(), 0);
    a.free_owner(1).unwrap();
    a.free_owner(2).unwrap();
    assert_eq!(a.ram_free(), 1 << 16);
}

#[test]
fn running_out_of_slots_keeps_memory_accounted() {
    // A 16-byte object from a 1 MiB untyped needs 16 splits (32 slots); give it 5.
    let mut a = setup(6, &[(0x10_0000, 20, false)]);
    let before = a.ram_free();
    assert_eq!(a.alloc(1, Obj::Small), Err(Error::OutOfSlots));
    assert_eq!(a.ram_free(), before);
    assert_eq!(a.owner(1).used, 0);
}

#[test]
fn device_frames_at_exact_paddr() {
    let mut a = setup(256, &[(0x10_0000, 20, false), (0xfe00_0000, 20, true)]);
    let ram = a.ram_free();
    let f = a.alloc_device(1, Obj::Page, 0xfe00_3000).unwrap();
    assert_eq!(a.paddr(f), Some(0xfe00_3000));
    assert_eq!(kernel_paddr(&mut a, f), 0xfe00_3000);
    assert_eq!(a.owner(1).used, 0, "device memory is not charged");
    assert_eq!(a.ram_free(), ram);
    assert_eq!(
        a.alloc_device(1, Obj::Page, 0xfe00_3100),
        Err(Error::Unaligned)
    );
    assert_eq!(
        a.alloc_device(1, Obj::Page, 0xfd00_0000),
        Err(Error::NoDeviceMemory)
    );
    a.free(f).unwrap();
    let again = a.alloc_device(1, Obj::Page, 0xfe00_3000).unwrap();
    assert_eq!(kernel_paddr(&mut a, again), 0xfe00_3000);
}

#[test]
fn freeing_wrong_slots_is_an_error() {
    let mut a = setup(64, &[(0x10_0000, 16, false)]);
    assert_eq!(
        a.free(0),
        Err(Error::NotAllocated),
        "root untyped is not an object"
    );
    let s = a.alloc(1, Obj::Page).unwrap();
    a.free(s).unwrap();
    assert_eq!(a.free(s), Err(Error::NotAllocated));
    assert_eq!(a.free(9999), Err(Error::NotAllocated));
}

#[test]
fn copy_slots_are_freed_with_their_owner() {
    let mut a = setup(64, &[(0x10_0000, 16, false)]);
    let slots = a.slots_free();
    let frame = a.alloc(3, Obj::Page).unwrap();
    let copy = a.alloc_copy(3).unwrap();
    assert_ne!(frame, copy);
    a.free_owner(3).unwrap();
    // Pieces split for the frame keep their slots; the copy slot comes back.
    a.alloc(3, Obj::Page).unwrap();
    a.free_owner(3).unwrap();
    let after_one_round = a.slots_free();
    for _ in 0..100 {
        a.alloc(3, Obj::Page).unwrap();
        a.alloc_copy(3).unwrap();
        a.free_owner(3).unwrap();
    }
    assert_eq!(a.slots_free(), after_one_round);
    assert!(after_one_round <= slots);
    assert_eq!(a.owner(3).objects, 0);
}

#[test]
fn freeing_in_any_order_merges_all_splits() {
    let mut a = setup(8192, &[(0x10_0000, 22, false)]);
    let (ram, slots) = (a.ram_free(), a.slots_free());
    let mut pages: Vec<Slot> = (0..1000).map(|_| a.alloc(1, Obj::Page).unwrap()).collect();
    // Every other one first, then the rest backwards: halves come free out of order.
    let odd: Vec<Slot> = pages.iter().copied().skip(1).step_by(2).collect();
    pages.retain(|p| !odd.contains(p));
    for s in odd.into_iter().chain(pages.into_iter().rev()) {
        a.free(s).unwrap();
    }
    assert_eq!(a.slots_free(), slots);
    assert_eq!(a.ram_free(), ram);
    // The whole untyped can be taken again in one piece.
    assert!(a.alloc(1, Obj::Untyped(22)).is_ok());
}

#[test]
fn halves_are_kept_while_slots_are_plenty() {
    let mut a = setup(8192, &[(0x10_0000, 22, false)]);
    a.set_merge_below(100);
    let slots = a.slots_free();
    let p = a.alloc(1, Obj::Page).unwrap();
    a.free(p).unwrap();
    // The split pieces stay (10 levels: 20 slots), ready for the next page.
    assert_eq!(a.slots_free(), slots - 20);
    let q = a.alloc(1, Obj::Page).unwrap();
    assert_eq!(a.slots_free(), slots - 21);
    a.free(q).unwrap();
}
