//! The glue between the `virtio-drivers` crate and seOS: DMA memory, bounce buffers,
//! BAR mappings and PCI configuration access for a virtio card (`nic`'s network cards,
//! `devices`' virtio-rng). The caller maps the card's registers and a DMA region (from `init`)
//! and hands their addresses here; the crate does the rest (virtqueues, feature negotiation).
//!
//! DMA region layout: `QUEUE_AREA` bytes of pages for the virtqueues, then `SLOTS` bounce
//! buffers of `SLOT` bytes (every packet is copied through one: the stack's buffers live in
//! ordinary memory whose physical address is unknown).
//!
//! ADR-51: the card goes through `dmaguard`. Its registers are mapped read-only:
//! every write is a `REG` request. A queue's descriptor table and available ring live in the
//! DMA region as a **shadow** that the crate writes; the device reads `dmaguard`'s copy, a
//! control object, which `SYNC` brings up to date (on the crate's notifications, and from the
//! caller after each batch: `sync`). The used ring is a control object the crate reads in place.
#![no_std]

use core::cell::UnsafeCell;
use core::mem::ManuallyDrop;
use core::ptr::NonNull;

use abi::dmaguard as g;
pub use virtio_drivers;
use virtio_drivers::transport::pci::bus::{ConfigurationAccess, DeviceFunction};
use virtio_drivers::{BufferDirection, PAGE_SIZE, PhysAddr};

/// Room for the two virtqueues' shadows: a 64-descriptor queue takes 2 pages, so this is twice
/// that.
const QUEUE_AREA: usize = 32 << 10;
/// A bounce buffer: one Ethernet frame (1514 bytes) plus the virtio header (12).
pub const SLOT: usize = 1536;
/// 64 receive buffers, 64 frames being sent, some slack. With the queue area: 248 KiB, so a
/// card's region is a 256 KiB piece (384 KiB before took a 512 KiB one).
const SLOTS: usize = 144;
/// Bytes of the DMA region this crate uses; the rest is the caller's.
pub const DRIVER_AREA: usize = QUEUE_AREA + SLOTS * SLOT;
/// The virtqueue pages of a small region (one small queue).
pub const SMALL_QUEUE_AREA: usize = 16 << 10;
/// Queues followed (virtio-net: 2; virtio-rng: 1).
const QUEUES: usize = 4;

/// A queue: its index, its descriptor table's control object (offset) and shadow (offset in
/// the DMA region).
#[derive(Clone, Copy)]
struct Queue {
    index: u16,
    size: u16,
    /// The shadow's available index at the last `SYNC`: none is needed while it is the same.
    synced: u16,
    object: u64,
    shadow: u64,
}

struct State {
    va: usize,
    pa: u64,
    /// The control zone's physical address.
    control_pa: u64,
    /// Bytes for the virtqueues, then bounce slots in use: `QUEUE_AREA` and `SLOTS` for a
    /// card; less for a small device in a small region (`devices`' virtio-rng).
    queue_area: usize,
    slots: usize,
    /// Next free page of the queue area (queues are made once and never freed).
    next_page: usize,
    /// Bounce slots in use (bit per slot).
    used: [u64; SLOTS.div_ceil(64)],
    /// Mapped BARs: physical address, where the caller mapped it, and its `dmaguard` slot,
    /// sorted by address.
    bars: [(u64, usize, u8); 6],
    nbars: usize,
    /// Descriptor-table objects handed out (`dma_alloc`): control offset and shadow offset,
    /// until `queue_set` names their queue.
    shadows: [(u64, u64); QUEUES],
    nshadows: usize,
    queues: [Queue; QUEUES],
    nqueues: usize,
}

struct Global(UnsafeCell<State>);

// SAFETY: the driver is single-threaded; the state is only touched from its one thread.
unsafe impl Sync for Global {}

static STATE: Global = Global(UnsafeCell::new(State {
    va: 0,
    pa: 0,
    control_pa: 0,
    queue_area: QUEUE_AREA,
    slots: SLOTS,
    next_page: 0,
    used: [0; SLOTS.div_ceil(64)],
    bars: [(0, 0, 0); 6],
    nbars: 0,
    shadows: [(0, 0); QUEUES],
    nshadows: 0,
    queues: [Queue {
        index: 0,
        size: 0,
        synced: 0,
        object: 0,
        shadow: 0,
    }; QUEUES],
    nqueues: 0,
}));

fn state() -> &'static mut State {
    // SAFETY: single-threaded (see `Global`), and no reference outlives a call below.
    unsafe { &mut *STATE.0.get() }
}

/// A request to `dmaguard`. A refusal means the driver asked for what it must not (`dmaguard`
/// has told `init`, which ends this process): stop here.
fn guard(code: u64, offset: u64, len: u64) -> u64 {
    libos::Handle::from_slot(g::CAP_GUARD)
        .call(ipc::Op::Control, code, offset, len)
        .expect("dmaguard refused a request")
}

/// Registers the DMA region: `len` bytes mapped at `va`, physically contiguous from `pa`. At
/// least `DRIVER_AREA` for a network card; a smaller region (at least `SMALL_QUEUE_AREA` and one
/// slot) gets a small queue area and as many slots as fit.
pub fn init_dma(va: usize, pa: u64, len: usize) {
    let (queue_area, slots) = if len >= DRIVER_AREA {
        (QUEUE_AREA, SLOTS)
    } else {
        assert!(len >= SMALL_QUEUE_AREA + SLOT, "DMA region too small");
        (SMALL_QUEUE_AREA, (len - SMALL_QUEUE_AREA) / SLOT)
    };
    let s = state();
    (s.va, s.pa, s.next_page, s.queue_area, s.slots) = (va, pa, 0, queue_area, slots);
    s.control_pa = guard(g::CONTROL_PA, 0, 0);
}

/// Registers a BAR the caller mapped: physical address `pa` is at `va`; `slot` is its BAR
/// number (`dmaguard`'s slot for it).
pub fn add_bar(slot: u8, pa: u64, va: usize) {
    let s = state();
    if s.nbars < s.bars.len() {
        s.bars[s.nbars] = (pa, va, slot);
        s.nbars += 1;
        s.bars[..s.nbars].sort_unstable_by_key(|b| b.0);
    }
}

/// The BAR slot and offset of the register mapped at `va`.
fn slot_of(va: usize) -> (u8, u64) {
    let s = state();
    let &(_, base, slot) = s.bars[..s.nbars]
        .iter()
        .filter(|b| b.1 <= va)
        .max_by_key(|b| b.1)
        .expect("register outside the mapped BARs");
    (slot, (va - base) as u64)
}

/// Shows the queues' new entries to the device (`SYNC`, each queue that has some);
/// `dmaguard` notifies it.
pub fn sync() {
    let s = state();
    for k in 0..s.nqueues {
        sync_queue(s, k);
    }
}

/// `SYNC` of queue `k`, if the crate made entries available since the last one (an IPC saved
/// per batch otherwise: `dmaguard` checks whatever it copies either way).
fn sync_queue(s: &mut State, k: usize) {
    let q = &mut s.queues[k];
    let at = s.va + q.shadow as usize + 16 * q.size as usize + 2;
    // SAFETY: the available ring's index, in the queue's shadow in the DMA region.
    let idx = unsafe { core::ptr::read_volatile(at as *const u16) };
    if idx != q.synced {
        guard(g::SYNC, q.object, q.shadow);
        q.synced = idx;
    }
}

/// Test builds (the "bad driver"): puts a descriptor for 64 bytes at physical
/// address `pa` (outside the DMA region) on queue `queue` and asks `dmaguard` to show it. It
/// refuses, and this process is ended; the queue's shadow is left as it is.
pub fn attack(queue: u16, pa: u64) {
    let s = state();
    let Some(q) = s.queues[..s.nqueues]
        .iter()
        .find(|q| q.index == queue)
        .copied()
    else {
        return;
    };
    let (n, sh) = (q.size as usize, s.va + q.shadow as usize);
    // SAFETY: the queue's shadow (descriptors, then the available ring) in the DMA region.
    unsafe {
        let d = sh as *mut u8;
        core::ptr::copy_nonoverlapping(pa.to_le_bytes().as_ptr(), d, 8);
        core::ptr::write_volatile((sh + 8) as *mut u32, 64);
        core::ptr::write_volatile((sh + 12) as *mut u32, 0);
        let idx = core::ptr::read_volatile((sh + 16 * n + 2) as *const u16);
        core::ptr::write_volatile((sh + 16 * n + 4 + 2 * (idx as usize % n)) as *mut u16, 0);
        core::ptr::write_volatile((sh + 16 * n + 2) as *mut u16, idx.wrapping_add(1));
    }
    guard(g::SYNC, q.object, q.shadow);
}

pub struct Hal;

// SAFETY: memory handed out is inside the DMA region (shadows, bounce slots) or the control zone
// (used rings, read-only here), which stay mapped and are not used for anything else. The
// physical address of a descriptor area is its control object's: the device reads that copy.
unsafe impl virtio_drivers::Hal for Hal {
    fn dma_alloc(pages: usize, direction: BufferDirection) -> (PhysAddr, NonNull<u8>) {
        let s = state();
        let bytes = (pages * PAGE_SIZE) as u64;
        match direction {
            BufferDirection::DriverToDevice => {
                let off = s.next_page * PAGE_SIZE;
                assert!(
                    off + pages * PAGE_SIZE <= s.queue_area && s.nshadows < QUEUES,
                    "virtqueue area full"
                );
                s.next_page += pages;
                let va = (s.va + off) as *mut u8;
                // SAFETY: inside the queue area, which nothing else uses.
                unsafe { core::ptr::write_bytes(va, 0, pages * PAGE_SIZE) };
                let object = guard(g::OBJECT, dmacheck::virtio::DESC as u64, bytes);
                s.shadows[s.nshadows] = (object, off as u64);
                s.nshadows += 1;
                (s.control_pa + object, NonNull::new(va).unwrap())
            }
            BufferDirection::DeviceToDriver => {
                let object = guard(g::OBJECT, dmacheck::virtio::USED as u64, bytes);
                let va = (g::CONTROL + object as usize) as *mut u8;
                (s.control_pa + object, NonNull::new(va).unwrap())
            }
            BufferDirection::Both => panic!("legacy virtio layout: not supported (ADR-51)"),
        }
    }

    unsafe fn dma_dealloc(_paddr: PhysAddr, _vaddr: NonNull<u8>, _pages: usize) -> i32 {
        0 // queues live as long as the driver
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, _size: usize) -> NonNull<u8> {
        let s = state();
        let (base, va, _) = s.bars[..s.nbars]
            .iter()
            .rev()
            .find(|b| b.0 <= paddr)
            .copied()
            .expect("BAR not mapped");
        NonNull::new((va as u64 + (paddr - base)) as *mut u8).unwrap()
    }

    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection) -> PhysAddr {
        let s = state();
        let len = buffer.len();
        assert!(len <= SLOT, "buffer larger than a bounce slot");
        let i = (0..s.slots)
            .find(|&i| s.used[i / 64] & (1 << (i % 64)) == 0)
            .expect("bounce slots exhausted");
        s.used[i / 64] |= 1 << (i % 64);
        let off = s.queue_area + i * SLOT;
        if direction != BufferDirection::DeviceToDriver {
            // SAFETY: `buffer` is valid for `len` bytes (the trait's contract); the slot is ours.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    buffer.as_ptr() as *const u8,
                    (s.va + off) as *mut u8,
                    len,
                )
            };
        }
        s.pa + off as u64
    }

    unsafe fn unshare(paddr: PhysAddr, buffer: NonNull<[u8]>, direction: BufferDirection) {
        let s = state();
        let off = (paddr - s.pa) as usize;
        let i = (off - s.queue_area) / SLOT;
        if direction != BufferDirection::DriverToDevice {
            // SAFETY: as in `share`; the device has finished with the slot.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (s.va + off) as *const u8,
                    buffer.as_ptr() as *mut u8,
                    buffer.len(),
                )
            };
        }
        s.used[i / 64] &= !(1 << (i % 64));
    }
}

/// Configuration space of the one function the caller drives, mapped at `va` (`MAP_PCI`
/// BAR 6, read-only: its registers are found through it). ADR-51: writes go through
/// `dmaguard`, except the BAR size probe (`virtio-drivers` writes all ones and reads the mask
/// back), which this answers from the BAR lengths `init` gave (`bar_len`, as in `PciInfo`).
pub struct Config {
    pub va: usize,
    pub bar_len: [u64; 6],
    /// BAR registers being probed (bit per register).
    probing: core::cell::Cell<u8>,
}

impl Config {
    pub fn new(va: usize, bar_len: [u64; 6]) -> Config {
        Config {
            va,
            bar_len,
            probing: core::cell::Cell::new(0),
        }
    }

    fn real(&self, offset: u8) -> u32 {
        // SAFETY: the 4 KiB configuration page is mapped at `va`; offsets are below 256.
        unsafe { core::ptr::read_volatile((self.va + offset as usize) as *const u32) }
    }
}

impl ConfigurationAccess for Config {
    fn read_word(&self, _function: DeviceFunction, offset: u8) -> u32 {
        let k = offset.wrapping_sub(0x10) as usize / 4;
        if (0x10..0x28).contains(&offset) && self.probing.get() & 1 << k != 0 {
            // The upper half of a 64-bit BAR (the one before says so) or a BAR's lower half.
            if k > 0 && self.real(offset - 4) & 0x6 == 0x4 && self.bar_len[k] == 0 {
                return (!(self.bar_len[k - 1].wrapping_sub(1)) >> 32) as u32;
            }
            return !(self.bar_len[k].wrapping_sub(1) as u32) & !0xf | self.real(offset) & 0xf;
        }
        self.real(offset)
    }

    fn write_word(&mut self, _function: DeviceFunction, offset: u8, data: u32) {
        if (0x10..0x28).contains(&offset) {
            let bit = 1 << ((offset - 0x10) / 4);
            let p = self.probing.get();
            self.probing
                .set(if data == u32::MAX { p | bit } else { p & !bit });
            return;
        }
        guard(g::CONFIG, offset as u64, data as u64);
    }

    unsafe fn unsafe_clone(&self) -> Self {
        Config::new(self.va, self.bar_len)
    }
}

/// Where the virtio common configuration is (`cfg_type` 1 among the function's vendor
/// capabilities): its BAR and offset in it.
pub fn common_cfg(config: &Config) -> Option<(u8, u32)> {
    virtio_cfg(config, 1)
}

/// Where the device-specific configuration is (`cfg_type` 4; virtio-net: MAC, status).
pub fn device_cfg(config: &Config) -> Option<(u8, u32)> {
    virtio_cfg(config, 4)
}

fn virtio_cfg(config: &Config, kind: u8) -> Option<(u8, u32)> {
    let df = DeviceFunction {
        bus: 0,
        device: 0,
        function: 0,
    };
    let byte = |off: u8| (config.read_word(df, off & !3) >> ((off & 3) * 8)) as u8;
    let mut cap = byte(0x34) & !3;
    for _ in 0..48 {
        if cap == 0 {
            return None;
        }
        if byte(cap) == 0x09 && byte(cap + 3) == kind {
            return Some((byte(cap + 4), config.read_word(df, cap + 8)));
        }
        cap = byte(cap + 1) & !3;
    }
    None
}

/// The PCI transport, whose common configuration is mapped at `common` (read-only). Never
/// dropped: its `Drop` resets the device with a write of its own (`Bus` does it instead).
pub struct Transport {
    pub inner: ManuallyDrop<virtio_drivers::transport::pci::PciTransport>,
    pub common: usize,
}

use virtio_drivers::transport::{DeviceStatus, DeviceType, InterruptStatus, Transport as T};

/// The bus a card sits on: PCI (QEMU, VirtualBox) or virtio-mmio (QEMU
/// `virt`'s `virtio-net-device`, version 2), its registers mapped read-only at the address
/// given. The driver above sees one `Transport` either way; its writes go through `dmaguard`.
pub enum Bus {
    Pci(Transport),
    Mmio(
        ManuallyDrop<virtio_drivers::transport::mmio::MmioTransport<'static>>,
        usize,
    ),
}

impl Drop for Bus {
    /// Resets the device, as the transports' own `Drop` would, through `dmaguard`.
    fn drop(&mut self) {
        self.write(Reg::Status, 0);
    }
}

/// Registers both transports have, by where each puts them.
#[derive(Clone, Copy)]
enum Reg {
    DeviceFeatureSelect,
    DeviceFeature,
    DriverFeatureSelect,
    DriverFeature,
    Status,
    QueueSelect,
    QueueMax,
    QueueSize,
    QueueEnable,
    /// Descriptor, driver or device area; low half.
    QueueAddr(usize),
}

impl Bus {
    /// Where register `r` is mapped, and its width.
    fn at(&self, r: Reg) -> (usize, u64) {
        match self {
            Bus::Pci(t) => {
                let (off, width) = match r {
                    Reg::DeviceFeatureSelect => (0x00, 4),
                    Reg::DeviceFeature => (0x04, 4),
                    Reg::DriverFeatureSelect => (0x08, 4),
                    Reg::DriverFeature => (0x0c, 4),
                    Reg::Status => (0x14, 1),
                    Reg::QueueSelect => (0x16, 2),
                    Reg::QueueMax | Reg::QueueSize => (0x18, 2),
                    Reg::QueueEnable => (0x1c, 2),
                    Reg::QueueAddr(k) => (0x20 + 8 * k, 4),
                };
                (t.common + off, width)
            }
            Bus::Mmio(_, va) => {
                let off = match r {
                    Reg::DeviceFeatureSelect => 0x14,
                    Reg::DeviceFeature => 0x10,
                    Reg::DriverFeatureSelect => 0x24,
                    Reg::DriverFeature => 0x20,
                    Reg::Status => 0x70,
                    Reg::QueueSelect => 0x30,
                    Reg::QueueMax => 0x34,
                    Reg::QueueSize => 0x38,
                    Reg::QueueEnable => 0x44,
                    Reg::QueueAddr(k) => 0x80 + 0x10 * k,
                };
                (va + off, 4)
            }
        }
    }

    fn read(&self, r: Reg) -> u32 {
        let (va, width) = self.at(r);
        // SAFETY: the transport's registers are mapped there (read-only device memory).
        unsafe {
            match width {
                1 => core::ptr::read_volatile(va as *const u8) as u32,
                2 => core::ptr::read_volatile(va as *const u16) as u32,
                _ => core::ptr::read_volatile(va as *const u32),
            }
        }
    }

    fn write(&self, r: Reg, value: u64) {
        let (va, width) = self.at(r);
        write_at(va, width, value);
    }
}

/// A register write through `dmaguard`: the register mapped at `va`, `width` bytes.
fn write_at(va: usize, width: u64, value: u64) {
    let (slot, off) = slot_of(va);
    guard(g::REG | width << 8, (slot as u64) << 32 | off, value);
}

/// Calls `$method` on whichever transport `$bus` holds.
macro_rules! on_bus {
    ($bus:expr, $t:ident => $call:expr) => {
        match $bus {
            Bus::Pci(Transport { inner: $t, .. }) => $call,
            Bus::Mmio($t, _) => $call,
        }
    };
}

impl T for Bus {
    fn device_type(&self) -> DeviceType {
        on_bus!(self, t => t.device_type())
    }
    fn read_device_features(&mut self) -> u64 {
        self.write(Reg::DeviceFeatureSelect, 0);
        let lo = self.read(Reg::DeviceFeature) as u64;
        self.write(Reg::DeviceFeatureSelect, 1);
        lo | (self.read(Reg::DeviceFeature) as u64) << 32
    }
    fn write_driver_features(&mut self, features: u64) {
        // ADR-59: a device behind an IOMMU (QEMU's `iommu_platform=on`) offers
        // ACCESS_PLATFORM and requires it: its DMA goes through the SMMU, which maps the
        // physical addresses seOS gives it one to one. `virtio-drivers` does not ask for it.
        const ACCESS_PLATFORM: u64 = 1 << 33;
        let features = features | self.read_device_features() & ACCESS_PLATFORM;
        self.write(Reg::DriverFeatureSelect, 0);
        self.write(Reg::DriverFeature, features & 0xffff_ffff);
        self.write(Reg::DriverFeatureSelect, 1);
        self.write(Reg::DriverFeature, features >> 32);
    }
    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.write(Reg::QueueSelect, queue as u64);
        self.read(Reg::QueueMax)
    }
    /// The crate's notification: the queue's new entries, through `dmaguard` (which notifies).
    fn notify(&mut self, queue: u16) {
        let s = state();
        if let Some(k) = s.queues[..s.nqueues].iter().position(|q| q.index == queue) {
            sync_queue(s, k);
        }
    }
    fn get_status(&self) -> DeviceStatus {
        DeviceStatus::from_bits_truncate(self.read(Reg::Status))
    }
    fn set_status(&mut self, status: DeviceStatus) {
        self.write(Reg::Status, status.bits() as u64);
    }
    fn set_guest_page_size(&mut self, _size: u32) {}
    fn requires_legacy_layout(&self) -> bool {
        on_bus!(self, t => t.requires_legacy_layout())
    }
    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    ) {
        self.write(Reg::QueueSelect, queue as u64);
        self.write(Reg::QueueSize, size as u64);
        // 64-bit addresses as two 32-bit halves: VirtualBox stops the VM on a 64-bit access to
        // its common configuration (a guru meditation).
        for (k, addr) in [descriptors, driver_area, device_area]
            .into_iter()
            .enumerate()
        {
            let (va, _) = self.at(Reg::QueueAddr(k));
            write_at(va, 4, addr & 0xffff_ffff);
            write_at(va + 4, 4, addr >> 32);
        }
        self.write(Reg::QueueEnable, 1);
        let s = state();
        let object = descriptors - s.control_pa;
        if let Some(&(_, shadow)) = s.shadows[..s.nshadows].iter().find(|o| o.0 == object)
            && s.nqueues < QUEUES
        {
            s.queues[s.nqueues] = Queue {
                index: queue,
                size: size as u16,
                synced: 0,
                object,
                shadow,
            };
            s.nqueues += 1;
        }
    }
    fn queue_unset(&mut self, _queue: u16) {
        // Queues live as long as the driver; a reset (status 0) stops them.
    }
    fn queue_used(&mut self, queue: u16) -> bool {
        self.write(Reg::QueueSelect, queue as u64);
        self.read(Reg::QueueEnable) == 1
    }
    fn ack_interrupt(&mut self) -> InterruptStatus {
        match self {
            // Reading the ISR acknowledges it.
            Bus::Pci(t) => t.inner.ack_interrupt(),
            Bus::Mmio(_, va) => {
                // SAFETY: InterruptStatus is a 32-bit register at 0x60 of the mapped page.
                let status = unsafe { core::ptr::read_volatile((*va + 0x60) as *const u32) };
                write_at(*va + 0x64, 4, status as u64);
                InterruptStatus::from_bits_truncate(status)
            }
        }
    }
    fn read_config_generation(&self) -> u32 {
        on_bus!(self, t => t.read_config_generation())
    }
    fn read_config_space<V: zerocopy::FromBytes + zerocopy::IntoBytes>(
        &self,
        offset: usize,
    ) -> virtio_drivers::Result<V> {
        on_bus!(self, t => t.read_config_space(offset))
    }
    fn write_config_space<V: zerocopy::IntoBytes + zerocopy::Immutable>(
        &mut self,
        _offset: usize,
        _value: V,
    ) -> virtio_drivers::Result<()> {
        Err(virtio_drivers::Error::Unsupported)
    }
}
