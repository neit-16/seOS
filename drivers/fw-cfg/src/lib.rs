//! QEMU's firmware configuration device, MMIO flavour (`qemu,fw-cfg-mmio`; VirtualBox ARM has
//! the same one),. Just enough for `ramfb`: check the device, find a file by name,
//! write it through the DMA interface (the data register is read-only since QEMU 2.4).
#![no_std]

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};

const DATA: usize = 0x00;
const SELECTOR: usize = 0x08;
const DMA_ADDRESS: usize = 0x10;

const KEY_SIGNATURE: u16 = 0x0000;
const KEY_FEATURES: u16 = 0x0001;
const KEY_FILE_DIR: u16 = 0x0019;
const FEATURE_DMA: u32 = 1 << 1;

const DMA_ERROR: u32 = 0x01;
const DMA_SELECT: u32 = 0x08;
const DMA_WRITE: u32 = 0x10;

/// Bytes of the DMA access header that `write` puts in front of the data.
pub const DMA_HEADER: usize = 16;
/// Polls of the DMA control word before giving up (the device finishes before the write
/// returns on QEMU and VirtualBox; this only guards against a broken one).
const DMA_POLLS: u32 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No "QEMU" signature, or no DMA interface.
    NotFwCfg,
    /// The scratch region is smaller than `DMA_HEADER` + the data.
    TooLarge,
    /// The device reported an error, or never finished.
    Dma,
}

pub struct FwCfg {
    base: usize,
}

/// One entry of the file directory: size (big-endian), selector, reserved, name (NUL-padded).
pub fn dir_entry(e: &[u8; 64]) -> (u32, u16, &[u8]) {
    let size = u32::from_be_bytes([e[0], e[1], e[2], e[3]]);
    let select = u16::from_be_bytes([e[4], e[5]]);
    let name = &e[8..];
    let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    (size, select, &name[..len])
}

impl FwCfg {
    /// # Safety
    /// `base` must map the device's registers (device memory) while the value lives, and
    /// nothing else may use the device meanwhile.
    pub unsafe fn new(base: usize) -> Result<FwCfg, Error> {
        let fw = FwCfg { base };
        fw.select(KEY_SIGNATURE);
        let mut sig = [0; 4];
        fw.read(&mut sig);
        fw.select(KEY_FEATURES);
        let mut features = [0; 4];
        fw.read(&mut features);
        // The features word is little-endian, unlike everything else here.
        if &sig != b"QEMU" || u32::from_le_bytes(features) & FEATURE_DMA == 0 {
            return Err(Error::NotFwCfg);
        }
        Ok(fw)
    }

    fn select(&self, key: u16) {
        // SAFETY: `new`'s contract: the registers are mapped at `base`.
        unsafe { write_volatile((self.base + SELECTOR) as *mut u16, key.to_be()) }
    }

    fn read(&self, out: &mut [u8]) {
        for b in out {
            // SAFETY: as in `select`; byte reads of the data register stream the item.
            *b = unsafe { read_volatile((self.base + DATA) as *const u8) };
        }
    }

    /// The selector and size of file `name`.
    pub fn find(&self, name: &str) -> Option<(u16, u32)> {
        self.select(KEY_FILE_DIR);
        let mut count = [0; 4];
        self.read(&mut count);
        for _ in 0..u32::from_be_bytes(count) {
            let mut e = [0; 64];
            self.read(&mut e);
            let (size, select, n) = dir_entry(&e);
            if n == name.as_bytes() {
                return Some((select, size));
            }
        }
        None
    }

    /// Writes `data` to item `select` by DMA. `scratch` (mapped at `scratch_pa`, coherent RAM)
    /// holds the access header and a copy of the data while the device reads them.
    pub fn write(
        &self,
        select: u16,
        data: &[u8],
        scratch: &mut [u8],
        scratch_pa: u64,
    ) -> Result<(), Error> {
        let end = DMA_HEADER + data.len();
        if scratch.len() < end {
            return Err(Error::TooLarge);
        }
        let control = (select as u32) << 16 | DMA_SELECT | DMA_WRITE;
        scratch[0..4].copy_from_slice(&control.to_be_bytes());
        scratch[4..8].copy_from_slice(&(data.len() as u32).to_be_bytes());
        scratch[8..16].copy_from_slice(&(scratch_pa + DMA_HEADER as u64).to_be_bytes());
        scratch[DMA_HEADER..end].copy_from_slice(data);
        fence(Ordering::SeqCst);
        // SAFETY: as in `select`. Writing the header's address starts the transfer.
        unsafe { write_volatile((self.base + DMA_ADDRESS) as *mut u64, scratch_pa.to_be()) };
        let word = scratch.as_ptr() as *const u32;
        for _ in 0..DMA_POLLS {
            fence(Ordering::SeqCst);
            // SAFETY: `word` points at the header in `scratch`, which the device clears.
            match u32::from_be(unsafe { read_volatile(word) }) {
                0 => return Ok(()),
                c if c & DMA_ERROR != 0 => return Err(Error::Dma),
                _ => core::hint::spin_loop(),
            }
        }
        Err(Error::Dma)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dir_entry() {
        let mut e = [0u8; 64];
        e[..4].copy_from_slice(&28u32.to_be_bytes());
        e[4..6].copy_from_slice(&0x0025u16.to_be_bytes());
        e[8..17].copy_from_slice(b"etc/ramfb");
        assert_eq!(super::dir_entry(&e), (28, 0x25, &b"etc/ramfb"[..]));
    }
}
