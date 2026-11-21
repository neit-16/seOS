//! The glue between the `virtio-drivers` crate and seOS: DMA memory, bounce buffers,
//! BAR mappings and PCI configuration access for a virtio-net card. `net` maps the card's
//! registers and a 2 MiB DMA region (from `init`) and hands their addresses here; the crate
//! does the rest (virtqueues, feature negotiation).
//!
//! DMA region layout: `QUEUE_AREA` bytes of pages for the virtqueues, then `SLOTS` bounce
//! buffers of `SLOT` bytes (every packet is copied through one: the stack's buffers live in
//! ordinary memory whose physical address is unknown), then whatever the caller keeps for
//! itself (`net`'s socket buffers).
#![no_std]

use core::cell::UnsafeCell;
use core::ptr::NonNull;

pub use virtio_drivers;
use virtio_drivers::transport::pci::bus::{ConfigurationAccess, DeviceFunction};
use virtio_drivers::{BufferDirection, PAGE_SIZE, PhysAddr};

/// Room for the two virtqueues' rings: a 64-descriptor queue takes 2 pages (4 in all), so
/// this is twice that.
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

struct State {
    va: usize,
    pa: u64,
    /// Bytes for the virtqueues, then bounce slots in use: `QUEUE_AREA` and `SLOTS` for a
    /// card; less for a small device in a small region (`devices`' virtio-rng).
    queue_area: usize,
    slots: usize,
    /// Next free page of the queue area (queues are made once and never freed).
    next_page: usize,
    /// Bounce slots in use (bit per slot).
    used: [u64; SLOTS.div_ceil(64)],
    /// Mapped BARs: physical address and where `net` mapped it, sorted by address.
    bars: [(u64, usize); 6],
    nbars: usize,
}

struct Global(UnsafeCell<State>);

// SAFETY: `net` is single-threaded; the state is only touched from its one thread.
unsafe impl Sync for Global {}

static STATE: Global = Global(UnsafeCell::new(State {
    va: 0,
    pa: 0,
    queue_area: QUEUE_AREA,
    slots: SLOTS,
    next_page: 0,
    used: [0; SLOTS.div_ceil(64)],
    bars: [(0, 0); 6],
    nbars: 0,
}));

fn state() -> &'static mut State {
    // SAFETY: single-threaded (see `Global`), and no reference outlives a call below.
    unsafe { &mut *STATE.0.get() }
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
}

/// Registers a BAR the caller mapped: physical address `pa` is at `va`.
pub fn add_bar(pa: u64, va: usize) {
    let s = state();
    if s.nbars < s.bars.len() {
        s.bars[s.nbars] = (pa, va);
        s.nbars += 1;
        s.bars[..s.nbars].sort_unstable_by_key(|b| b.0);
    }
}

pub struct Hal;

// SAFETY: memory handed out is inside the DMA region, which stays mapped and is not used for
// anything else; physical addresses match because the region is contiguous.
unsafe impl virtio_drivers::Hal for Hal {
    fn dma_alloc(pages: usize, _direction: BufferDirection) -> (PhysAddr, NonNull<u8>) {
        let s = state();
        let off = s.next_page * PAGE_SIZE;
        assert!(
            off + pages * PAGE_SIZE <= s.queue_area,
            "virtqueue area full"
        );
        s.next_page += pages;
        let va = (s.va + off) as *mut u8;
        // SAFETY: inside the queue area, which nothing else uses.
        unsafe { core::ptr::write_bytes(va, 0, pages * PAGE_SIZE) };
        (s.pa + off as u64, NonNull::new(va).unwrap())
    }

    unsafe fn dma_dealloc(_paddr: PhysAddr, _vaddr: NonNull<u8>, _pages: usize) -> i32 {
        0 // queues live as long as the driver
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, _size: usize) -> NonNull<u8> {
        let s = state();
        let (base, va) = s.bars[..s.nbars]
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

/// Configuration space of the one function `net` drives, mapped at `va` (`MAP_PCI` BAR 6).
pub struct Config {
    pub va: usize,
}

impl ConfigurationAccess for Config {
    fn read_word(&self, _function: DeviceFunction, offset: u8) -> u32 {
        // SAFETY: the 4 KiB configuration page is mapped at `va`; offsets are below 256.
        unsafe { core::ptr::read_volatile((self.va + offset as usize) as *const u32) }
    }

    fn write_word(&mut self, _function: DeviceFunction, offset: u8, data: u32) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile((self.va + offset as usize) as *mut u32, data) }
    }

    unsafe fn unsafe_clone(&self) -> Self {
        Config { va: self.va }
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

/// `PciTransport`, except that the queue addresses (64-bit registers) are written as two
/// 32-bit halves, as the virtio spec allows: VirtualBox stops the VM on a 64-bit access to its
/// common configuration (a guru meditation), QEMU accepts both.
pub struct Transport {
    pub inner: virtio_drivers::transport::pci::PciTransport,
    /// Where the common configuration is mapped.
    pub common: usize,
}

use virtio_drivers::transport::{DeviceStatus, DeviceType, InterruptStatus, Transport as T};

impl T for Transport {
    fn device_type(&self) -> DeviceType {
        self.inner.device_type()
    }
    fn read_device_features(&mut self) -> u64 {
        self.inner.read_device_features()
    }
    fn write_driver_features(&mut self, features: u64) {
        self.inner.write_driver_features(features)
    }
    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.inner.max_queue_size(queue)
    }
    fn notify(&mut self, queue: u16) {
        self.inner.notify(queue)
    }
    fn get_status(&self) -> DeviceStatus {
        self.inner.get_status()
    }
    fn set_status(&mut self, status: DeviceStatus) {
        self.inner.set_status(status)
    }
    fn set_guest_page_size(&mut self, size: u32) {
        self.inner.set_guest_page_size(size)
    }
    fn requires_legacy_layout(&self) -> bool {
        self.inner.requires_legacy_layout()
    }
    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    ) {
        let c = self.common;
        // SAFETY: the common configuration is mapped at `c` (device memory, virtio 1.0 layout).
        unsafe {
            let w16 = |off: usize, v: u16| core::ptr::write_volatile((c + off) as *mut u16, v);
            let w64 = |off: usize, v: u64| {
                core::ptr::write_volatile((c + off) as *mut u32, v as u32);
                core::ptr::write_volatile((c + off + 4) as *mut u32, (v >> 32) as u32);
            };
            w16(0x16, queue); // queue_select
            w16(0x18, size as u16); // queue_size
            w64(0x20, descriptors); // queue_desc
            w64(0x28, driver_area); // queue_driver
            w64(0x30, device_area); // queue_device
            w16(0x1c, 1); // queue_enable
        }
    }
    fn queue_unset(&mut self, queue: u16) {
        self.inner.queue_unset(queue)
    }
    fn queue_used(&mut self, queue: u16) -> bool {
        self.inner.queue_used(queue)
    }
    fn ack_interrupt(&mut self) -> InterruptStatus {
        self.inner.ack_interrupt()
    }
    fn read_config_generation(&self) -> u32 {
        self.inner.read_config_generation()
    }
    fn read_config_space<V: zerocopy::FromBytes + zerocopy::IntoBytes>(
        &self,
        offset: usize,
    ) -> virtio_drivers::Result<V> {
        self.inner.read_config_space(offset)
    }
    fn write_config_space<V: zerocopy::IntoBytes + zerocopy::Immutable>(
        &mut self,
        offset: usize,
        value: V,
    ) -> virtio_drivers::Result<()> {
        self.inner.write_config_space(offset, value)
    }
}

/// The bus a card sits on: PCI (QEMU, VirtualBox) or virtio-mmio (QEMU
/// `virt`'s `virtio-net-device`). The driver above sees one `Transport` either way.
pub enum Bus {
    Pci(Transport),
    Mmio(virtio_drivers::transport::mmio::MmioTransport<'static>),
}

/// Calls `$method` on whichever transport `$bus` holds.
macro_rules! on_bus {
    ($bus:expr, $t:ident => $call:expr) => {
        match $bus {
            Bus::Pci($t) => $call,
            Bus::Mmio($t) => $call,
        }
    };
}

impl T for Bus {
    fn device_type(&self) -> DeviceType {
        on_bus!(self, t => t.device_type())
    }
    fn read_device_features(&mut self) -> u64 {
        on_bus!(self, t => t.read_device_features())
    }
    fn write_driver_features(&mut self, features: u64) {
        on_bus!(self, t => t.write_driver_features(features))
    }
    fn max_queue_size(&mut self, queue: u16) -> u32 {
        on_bus!(self, t => t.max_queue_size(queue))
    }
    fn notify(&mut self, queue: u16) {
        on_bus!(self, t => t.notify(queue))
    }
    fn get_status(&self) -> DeviceStatus {
        on_bus!(self, t => t.get_status())
    }
    fn set_status(&mut self, status: DeviceStatus) {
        on_bus!(self, t => t.set_status(status))
    }
    fn set_guest_page_size(&mut self, size: u32) {
        on_bus!(self, t => t.set_guest_page_size(size))
    }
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
        on_bus!(self, t => t.queue_set(queue, size, descriptors, driver_area, device_area))
    }
    fn queue_unset(&mut self, queue: u16) {
        on_bus!(self, t => t.queue_unset(queue))
    }
    fn queue_used(&mut self, queue: u16) -> bool {
        on_bus!(self, t => t.queue_used(queue))
    }
    fn ack_interrupt(&mut self) -> InterruptStatus {
        on_bus!(self, t => t.ack_interrupt())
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
        offset: usize,
        value: V,
    ) -> virtio_drivers::Result<()> {
        on_bus!(self, t => t.write_config_space(offset, value))
    }
}
