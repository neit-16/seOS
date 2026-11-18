//! `ramfb`: the guest picks RAM for the framebuffer and tells the machine where it
//! is by writing `etc/ramfb` through `fw_cfg`. QEMU's `-device ramfb` and VirtualBox ARM's
//! `QemuRamFB` read the same 28-byte record.
#![no_std]

use fw_cfg::FwCfg;

/// DRM fourcc of XRGB8888, the only format the system uses.
pub const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub const BYTES_PER_PIXEL: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The machine has no ramfb device.
    NoRamfb,
    FwCfg(fw_cfg::Error),
}

/// The record: address, fourcc, flags, width, height, stride; all big-endian.
pub fn config(fb_pa: u64, width: u32, height: u32) -> [u8; 28] {
    let mut c = [0; 28];
    c[0..8].copy_from_slice(&fb_pa.to_be_bytes());
    c[8..12].copy_from_slice(&XRGB8888.to_be_bytes());
    c[16..20].copy_from_slice(&width.to_be_bytes());
    c[20..24].copy_from_slice(&height.to_be_bytes());
    c[24..28].copy_from_slice(&(width * BYTES_PER_PIXEL as u32).to_be_bytes());
    c
}

/// Shows the `width` × `height` XRGB8888 framebuffer at `fb_pa`. `scratch` as in
/// `FwCfg::write`.
pub fn set_mode(
    fw: &FwCfg,
    fb_pa: u64,
    width: u32,
    height: u32,
    scratch: &mut [u8],
    scratch_pa: u64,
) -> Result<(), Error> {
    let (select, _) = fw.find("etc/ramfb").ok_or(Error::NoRamfb)?;
    fw.write(select, &config(fb_pa, width, height), scratch, scratch_pa)
        .map_err(Error::FwCfg)
}

#[cfg(test)]
mod tests {
    #[test]
    fn config() {
        let c = super::config(0x4000_0000, 1280, 800);
        assert_eq!(&c[..8], &[0, 0, 0, 0, 0x40, 0, 0, 0]);
        assert_eq!(&c[8..12], b"42RX");
        assert_eq!(&c[24..], &(1280u32 * 4).to_be_bytes());
    }
}
