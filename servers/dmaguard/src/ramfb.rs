//! `ui`'s screen (ADR-51): `ramfb` is set up by writing a record that holds the framebuffer's
//! physical address through fw-cfg's DMA interface. `dmaguard` does both: the framebuffer must
//! lie in `ui`'s data zone (its framebuffer, as `init` gave it), and the access record is in a
//! control object.

use core::sync::atomic::Ordering::Relaxed;

use abi::dmaguard as g;
use dmacheck::{Denied, fwcfg};

use crate::{Guard, Refused, table, window};

/// `RAMFB_SHOW`: 0 shown; 1 no fw-cfg or no `ramfb` on this machine; 2 the device failed.
pub fn show(guard: &mut Guard, i: usize, offset: u64, size: u64) -> Result<u64, Refused> {
    let (w, h) = ((size >> 32) as u32, size as u32);
    let data = guard.slots[i].data(i);
    let fb = data
        .start
        .checked_add(offset)
        .ok_or(Refused(Denied::Buffer, offset))?;
    if w == 0 || h == 0 || !data.holds(fb, w as u64 * h as u64 * 4) {
        return Err(Refused(Denied::Buffer, offset));
    }
    let t = &table().windows[i];
    if t.bar_len[g::BAR_MMIO].load(Relaxed) == 0 {
        return Ok(1);
    }
    let regs = window(i)
        + g::W_BAR
        + g::BAR_MMIO * g::BAR_SPAN
        + (t.bar_pa[g::BAR_MMIO].load(Relaxed) & (abi::PAGE as u64 - 1)) as usize;
    let control = t.control_pa.load(Relaxed);
    let scratch = match guard.slots[i]
        .objects
        .iter()
        .find(|o| o.kind == fwcfg::SCRATCH)
    {
        Some(o) => o.pa - control,
        None => guard.object(i, fwcfg::SCRATCH, abi::PAGE as u64)?,
    };
    // SAFETY: the fw-cfg page is mapped read-write in this window (BAR_MMIO), the device's
    // registers at its address within it.
    let Ok(fw) = (unsafe { fw_cfg::FwCfg::new(regs) }) else {
        return Ok(1);
    };
    // SAFETY: the scratch object is a page of this window's control zone, mapped here, which
    // nothing else uses.
    let page = unsafe {
        core::slice::from_raw_parts_mut(
            (window(i) + g::W_CONTROL + scratch as usize) as *mut u8,
            abi::PAGE,
        )
    };
    match ramfb::set_mode(&fw, fb, w, h, page, control + scratch) {
        Ok(()) => Ok(0),
        Err(ramfb::Error::NoRamfb) => Ok(1),
        Err(_) => Ok(2),
    }
}
