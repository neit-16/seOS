//! USB pipes (ADR-49), for root's programs: class drivers that move data on the
//! bulk and interrupt endpoints of USB devices `usb` does not use itself (`docs/ipc/usb.md`).

use alloc::vec::Vec;

use crate::{Handle, Result, init};

/// A device on the USB host, as `usb` lists it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Device {
    pub slot: u8,
    pub port: u8,
    /// Class, subclass and protocol of the interface in use (3: HID, `usb`'s own).
    pub class: (u8, u8, u8),
    pub vendor: u16,
    pub product: u16,
    /// Address (bit 7: IN), attributes (2 bulk, 3 interrupt), max packet size.
    pub endpoints: [(u8, u8, u16); 4],
    pub endpoint_count: usize,
}

fn usb() -> Handle {
    Handle::from_slot(abi::CAP_USB)
}

fn shm() -> &'static mut [u8] {
    // SAFETY: init maps the usb session there (`USB_CONNECT`); this thread alone uses it.
    unsafe { core::slice::from_raw_parts_mut(abi::SHM_USB as *mut u8, abi::SHM_USB_SIZE) }
}

/// Asks `init` for a handle to `usb` (root only); again does nothing.
pub fn connect() -> Result<()> {
    init().control(abi::init::USB_CONNECT, 0).map(drop)
}

/// The devices found.
pub fn list() -> Result<Vec<Device>> {
    let n = usb().control(abi::usb::LIST, 0)? as usize;
    let records = shm()
        .as_chunks::<{ abi::usb::DEVICE_LEN }>()
        .0
        .iter()
        .take(n);
    Ok(records
        .map(|r| {
            let mut d = Device {
                slot: r[0],
                port: r[1],
                class: (r[2], r[3], r[4]),
                endpoint_count: (r[5] as usize).min(4),
                vendor: u16::from_le_bytes([r[8], r[9]]),
                product: u16::from_le_bytes([r[10], r[11]]),
                ..Device::default()
            };
            for (k, e) in d.endpoints.iter_mut().enumerate() {
                let at = 16 + 4 * k;
                *e = (r[at], r[at + 1], u16::from_le_bytes([r[at + 2], r[at + 3]]));
            }
            d
        })
        .collect())
}

/// Sends `data` (at most `SHM_USB_SIZE` bytes) on OUT endpoint `endpoint` of device `slot`;
/// returns the bytes sent.
pub fn send(slot: u8, endpoint: u8, data: &[u8]) -> Result<usize> {
    shm()[..data.len()].copy_from_slice(data);
    transfer(slot, endpoint, data.len())
}

/// Receives up to `buf.len()` bytes on IN endpoint `endpoint` (bit 7 set) of device `slot`;
/// returns how many came.
pub fn receive(slot: u8, endpoint: u8, buf: &mut [u8]) -> Result<usize> {
    let n = transfer(slot, endpoint, buf.len())?;
    buf[..n].copy_from_slice(&shm()[..n]);
    Ok(n)
}

fn transfer(slot: u8, endpoint: u8, len: usize) -> Result<usize> {
    let at = slot as u64 | (endpoint as u64) << 8;
    let n = usb().call(ipc::Op::Control, abi::usb::TRANSFER, at, len as u64)?;
    Ok((n as usize).min(len))
}
