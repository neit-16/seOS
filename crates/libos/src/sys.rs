//! System calls: process and service management, power, PCI and
//! DMA for drivers. Counted apart from the application API (`docs/app-dev`).

use crate::{Error, Pid, Result, devices, fs, init, init_shm};

/// The processes, into `out`; returns how many were written.
pub fn ps(out: &mut [abi::ProcInfo]) -> Result<usize> {
    let n = init().control(abi::init::PS, 0)? as usize;
    let records = init_shm().as_ptr().cast::<abi::ProcInfo>();
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        // SAFETY: init wrote `n` records into the page; read unaligned, they are plain data.
        *slot = unsafe { records.add(i).read_unaligned() };
    }
    Ok(n.min(out.len()))
}

/// The system services (`init`'s service manager), into `out`; returns how many were written.
pub fn services(out: &mut [abi::ServiceInfo]) -> Result<usize> {
    let n = init().control(abi::init::SVC_LIST, 0)? as usize;
    let records = init_shm().as_ptr().cast::<abi::ServiceInfo>();
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        // SAFETY: init wrote `n` records into the page; read unaligned, they are plain data.
        *slot = unsafe { records.add(i).read_unaligned() };
    }
    Ok(n.min(out.len()))
}

/// Root only: ends system service `index` (of [`services`]) and starts it again.
pub fn restart_service(index: usize) -> Result<()> {
    init()
        .control(abi::init::SVC_RESTART, index as u64)
        .map(drop)
}

/// ADR-46, `svcmgr` only: its decision on system service `index` (of
/// [`services`]): `abi::init::SVC_START`, `SVC_LATER` or `SVC_STOPPED`.
pub fn set_service(index: usize, action: u64) -> Result<()> {
    init()
        .call(ipc::Op::Control, abi::init::SVC_SET, index as u64, action)
        .map(drop)
}

/// Root only: sets the wall clock to `secs` since the Unix epoch (`date -s`).
pub fn set_wall_clock(secs: u64) -> Result<()> {
    devices()
        .call(
            ipc::Op::Control,
            abi::devices::SET_WALL_CLOCK,
            secs * 1_000_000,
            abi::devices::clock::MANUAL,
        )
        .map(drop)
}

/// Where the wall clock was last set from (`abi::devices::clock::*`).
pub fn clock_source() -> Result<u64> {
    devices().control(abi::devices::CLOCK_SOURCE, 0)
}

/// Total and free RAM.
pub fn meminfo() -> Result<abi::MemInfo> {
    init().control(abi::init::MEMINFO, 0)?;
    // SAFETY: init wrote a MemInfo at the start of the page.
    Ok(unsafe { init_shm().as_ptr().cast::<abi::MemInfo>().read_unaligned() })
}

/// The PCI functions on bus 0, as `devices` found them.
pub fn pci_devices(out: &mut [abi::PciInfo]) -> Result<usize> {
    let n = devices().control(abi::devices::PCI_COUNT, 0)? as usize;
    for (i, info) in out.iter_mut().take(n).enumerate() {
        let get =
            |f: u64| devices().control(abi::devices::PCI_INFO, i as u64 * abi::pci::FIELDS + f);
        let id = get(abi::pci::FIELD_ID)?;
        *info = abi::PciInfo {
            bdf: id as u16,
            vendor: (id >> 16) as u16,
            device: (id >> 32) as u16,
            irq: (id >> 48) as u16,
            class: get(abi::pci::FIELD_CLASS)? as u32,
            ..abi::PciInfo::default()
        };
        for k in 0..6 {
            info.bar[k] = get(abi::pci::FIELD_BAR + k as u64)?;
            info.bar_len[k] = get(abi::pci::FIELD_BAR_LEN + k as u64)?;
        }
    }
    Ok(n.min(out.len()))
}

/// Servers only: maps BAR `bar` of PCI function `bdf` (bus 0) into this process and
/// returns the address of its registers.
/// ADR-54: drivers' device requests go to `sysinit`.
fn sysinit() -> crate::Handle {
    crate::Handle::from_slot(abi::CAP_SYSINIT)
}

pub fn map_pci(bdf: u16, bar: u8) -> Result<usize> {
    sysinit()
        .control(abi::init::MAP_PCI, bdf as u64 | (bar as u64) << 8)
        .map(|v| v as usize)
}

/// Servers only: takes the IRQ handler of GIC interrupt `spi` (a PCIe INTx line) into
/// `CAP_IRQ`; it signals this process's notification with `NOTIFY_IRQ`.
pub fn pci_irq(spi: u16) -> Result<()> {
    sysinit().control(abi::init::PCI_IRQ, spi as u64).map(drop)
}

/// Servers only: `len` bytes of physically contiguous RAM, mapped at `abi::DMA`; returns the
/// physical address.
pub fn dma_alloc(len: usize) -> Result<u64> {
    sysinit().control(abi::init::DMA_ALLOC, len as u64)
}

/// Powers the machine off, after writing cached file data to the disk. Returns only if that
/// failed.
pub fn shutdown() -> Error {
    let _ = fs::sync();
    devices()
        .control(abi::devices::SHUTDOWN, 0)
        .err()
        .unwrap_or(Error::NotPermitted)
}

/// ADR-60: feeds the machine's watchdog (`svcmgr`; system processes and root).
pub fn feed_watchdog() -> Result<u64> {
    devices().control(abi::devices::WATCHDOG, 0)
}

/// Whether `svcmgr` fed the watchdogs since `devices` started.
pub fn watchdog_fed() -> Result<bool> {
    devices().control(abi::devices::WATCHDOG, 2).map(|v| v == 1)
}

/// Test builds (`wdtest hw`): stops the software watchdog, leaving the hardware one.
pub fn stop_software_watchdog() -> Result<u64> {
    devices().control(abi::devices::WATCHDOG, 1)
}

/// Resets the machine. Returns only if that failed.
pub fn reboot() -> Error {
    let _ = fs::sync();
    devices()
        .control(abi::devices::REBOOT, 0)
        .err()
        .unwrap_or(Error::NotPermitted)
}

pub fn kill(pid: Pid) -> Result<()> {
    init().control(abi::init::KILL, pid).map(drop)
}

/// The network settings and counters (`ifconfig`).
pub fn net_info() -> Result<abi::NetInfo> {
    crate::net::info()
}

/// The network interfaces, their addresses and counters (`ip link`, `ip addr`).
pub fn interfaces(out: &mut [abi::IfInfo]) -> Result<usize> {
    crate::net::interfaces(out)
}

/// The routes (`ip route`).
pub fn routes(out: &mut [abi::RouteInfo]) -> Result<usize> {
    crate::net::routes(out)
}

/// Neighbours heard from on the link (`ip neigh`).
pub fn neighbours(out: &mut [abi::NeighInfo]) -> Result<usize> {
    crate::net::neighbours(out)
}

/// Root: adds or removes an address of eth0 (until `net` starts again).
pub fn address(add: bool, addr: core::net::IpAddr, prefix: u8) -> Result<()> {
    crate::net::addr(add, addr, prefix)
}

/// Root: adds or removes a route (prefix 0: the default route) through `via`.
pub fn route(add: bool, dest: core::net::IpAddr, prefix: u8, via: core::net::IpAddr) -> Result<()> {
    crate::net::route(add, dest, prefix, via)
}

/// The machine's name (`net`'s, from `/etc/hostname`).
pub fn hostname() -> Result<alloc::string::String> {
    crate::net::hostname()
}

/// Root: renames the machine for the network (DHCP, mDNS) now; `hostname` also writes
/// `/etc/hostname` for the next start.
pub fn set_hostname(name: &str) -> Result<()> {
    crate::net::set_hostname(name)
}

/// One ICMP (or ICMPv6) echo request to `addr` with sequence number `seq`: the round trip.
pub fn ping(addr: core::net::IpAddr, seq: u16) -> Result<core::time::Duration> {
    crate::net::ping(addr, seq, 32, None)
}

/// [`ping`] with `size` payload bytes (at most 1472, IPv6 1452) and a hop limit (`ping -s`, `-t`).
pub fn ping_with(
    addr: core::net::IpAddr,
    seq: u16,
    size: usize,
    ttl: Option<u8>,
) -> Result<core::time::Duration> {
    crate::net::ping(addr, seq, size, ttl)
}
