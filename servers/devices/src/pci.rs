//! PCIe bus 0: scanned once at start through the ECAM `init` maps at `abi::ECAM`.
//! BARs the firmware left unassigned (QEMU booted with `-kernel`) get an address from the
//! MMIO window; memory space and bus mastering are enabled. Drivers ask `PCI_INFO`.

use abi::PciInfo;

pub const MAX: usize = 32;

pub struct Pci {
    pub list: [PciInfo; MAX],
    pub count: usize,
}

fn cfg(bdf: u16, reg: usize) -> *mut u32 {
    (abi::ECAM + ((bdf as usize & 0xff) << 12) + (reg & 0xffc)) as *mut u32
}

fn read(bdf: u16, reg: usize) -> u32 {
    // SAFETY: init maps bus 0's configuration space at abi::ECAM for devices alone.
    unsafe { core::ptr::read_volatile(cfg(bdf, reg)) }
}

fn write(bdf: u16, reg: usize, v: u32) {
    // SAFETY: as above.
    unsafe { core::ptr::write_volatile(cfg(bdf, reg), v) }
}

/// 16- and 8-bit registers a device decodes by width (the watchdog's).
pub fn write16(bdf: u16, reg: usize, v: u16) {
    let at = cfg(bdf, reg) as usize + (reg & 2);
    // SAFETY: as above; inside the function's configuration page.
    unsafe { core::ptr::write_volatile(at as *mut u16, v) }
}

pub fn write8(bdf: u16, reg: usize, v: u8) {
    let at = cfg(bdf, reg) as usize + (reg & 3);
    // SAFETY: as above.
    unsafe { core::ptr::write_volatile(at as *mut u8, v) }
}

/// Scans bus 0. `irq_base`: the GIC interrupt of INTA on device 0 (the DTB's interrupt-map);
/// the others follow the standard swizzle.
pub fn scan(mmio: u64, mmio_len: u64, irq_base: u16) -> Pci {
    let mut pci = Pci {
        list: [PciInfo::default(); MAX],
        count: 0,
    };
    let (mut next, end) = (mmio, mmio + mmio_len);
    for dev in 0..32u16 {
        let functions = if read(dev << 3, 0x0c) >> 16 & 0x80 != 0 {
            8
        } else {
            1
        };
        for f in 0..functions {
            let bdf = dev << 3 | f;
            let id = read(bdf, 0);
            if id & 0xffff == 0xffff || pci.count == MAX {
                continue;
            }
            let mut info = PciInfo {
                bdf,
                vendor: id as u16,
                device: (id >> 16) as u16,
                class: read(bdf, 0x08) >> 8,
                ..PciInfo::default()
            };
            let pin = (read(bdf, 0x3c) >> 8 & 0xff) as u16; // 1 = INTA
            if pin != 0 {
                info.irq = irq_base + (dev + pin - 1) % 4;
            }
            // Only header type 0 has BARs to set up; bridges are listed as they are.
            if (read(bdf, 0x0c) >> 16) as u8 & 0x7f == 0 {
                let mut k = 0;
                while k < 6 {
                    let reg = 0x10 + k * 4;
                    let lo = read(bdf, reg);
                    if lo & 1 != 0 {
                        k += 1; // I/O space: no port I/O on ARM
                        continue;
                    }
                    let wide = lo & 0x6 == 0x4;
                    // Size: write all ones, read the mask back, restore.
                    write(bdf, reg, 0xffff_ffff);
                    let mask_lo = read(bdf, reg) & !0xf;
                    write(bdf, reg, lo);
                    let (mut hi, mut mask_hi) = (0, 0);
                    if wide {
                        hi = read(bdf, reg + 4);
                        write(bdf, reg + 4, 0xffff_ffff);
                        mask_hi = read(bdf, reg + 4);
                        write(bdf, reg + 4, hi);
                    }
                    let len = if wide {
                        (!((mask_hi as u64) << 32 | mask_lo as u64)).wrapping_add(1)
                    } else {
                        (!mask_lo).wrapping_add(1) as u64
                    };
                    let mut addr = ((hi as u64) << 32 | lo as u64) & !0xf;
                    if addr == 0 && len != 0 {
                        let a = (next + len - 1) & !(len - 1);
                        if a + len <= end {
                            addr = a;
                            next = a + len;
                            write(bdf, reg, addr as u32 | (lo & 0xf));
                            if wide {
                                write(bdf, reg + 4, (addr >> 32) as u32);
                            }
                        }
                    }
                    if len != 0 {
                        info.bar[k] = addr;
                        info.bar_len[k] = len;
                    }
                    k += if wide { 2 } else { 1 };
                }
                // Memory space and bus mastering: the device answers and may DMA.
                write(bdf, 0x04, read(bdf, 0x04) | 0x6);
            }
            pci.list[pci.count] = info;
            pci.count += 1;
        }
    }
    pci
}

impl Pci {
    /// One field of `PCI_INFO` (`offset` = index * FIELDS + field).
    pub fn field(&self, offset: u64) -> Option<u64> {
        let i = self.list[..self.count].get((offset / abi::pci::FIELDS) as usize)?;
        Some(match offset % abi::pci::FIELDS {
            abi::pci::FIELD_ID => {
                i.bdf as u64
                    | (i.vendor as u64) << 16
                    | (i.device as u64) << 32
                    | (i.irq as u64) << 48
            }
            abi::pci::FIELD_CLASS => i.class as u64,
            f @ 2..=7 => i.bar[(f - 2) as usize],
            f @ 8..=13 => i.bar_len[(f - 8) as usize],
            _ => return None,
        })
    }
}
