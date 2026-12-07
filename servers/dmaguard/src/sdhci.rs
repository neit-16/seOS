//! SD host controllers: ADMA2 with 32-bit addresses only.
//!
//! The controller DMAs from three places: `SYSAD` (SDMA, which a write to it may even start),
//! the ADMA descriptor table at `ADMASYSADDR`, and the addresses in that table. So `SYSAD` is
//! never written; `ADMASYSADDR` only names the table `dmaguard` made (`dmacheck::sdhci`); a
//! command with the DMA bit is refused unless `HOSTCTL` selects ADMA2 (32-bit) and the table is
//! set. Entries reach the table only through `SYNC`: copied once from the driver's shadow,
//! checked, each written whole; the last ends it. A reset of everything (`SWRST`) puts the DMA
//! select back to SDMA, so it is followed. Every other register is refused, except the
//! command's argument, block size and count, clock, power, timeout and interrupt registers.

use dmacheck::{Denied, sdhci as sd};

use crate::{Guard, Refused, table, window};

const BLKSIZE: u64 = 0x04;
const ARGUMENT: u64 = 0x08;
const TRNMOD: u64 = 0x0c;
const HOSTCTL: u64 = 0x28;
const PWRCON: u64 = 0x29;
const CLKCON: u64 = 0x2c;
const TIMEOUTCON: u64 = 0x2e;
const SWRST: u64 = 0x2f;
const NORINTSTS: u64 = 0x30;
const NORINTSTSEN: u64 = 0x34;
const NORINTSIGEN: u64 = 0x38;
const ADMASYSADDR: u64 = 0x58;
const TRNS_DMA: u64 = 1;
const RESET_ALL: u64 = 1;

#[derive(Default)]
pub struct State {
    /// `HOSTCTL` selects ADMA2 with 32-bit addresses.
    adma2: bool,
    /// `ADMASYSADDR` names the table, which holds at least one synced run.
    table_set: bool,
    synced: bool,
    /// The table: control offset, shadow offset in the data zone.
    table: Option<(u64, u64)>,
}

pub fn reg(
    guard: &mut Guard,
    i: usize,
    bar: usize,
    off: u64,
    width: u64,
    value: u64,
) -> Result<(), Refused> {
    let refused = || Refused(Denied::Field, off);
    if bar != 0 {
        return Err(refused());
    }
    let s = &mut guard.slots[i].sdhci;
    match (off, width) {
        (BLKSIZE | ARGUMENT | NORINTSTS | NORINTSTSEN | NORINTSIGEN, 4) => {}
        (PWRCON | TIMEOUTCON, 1) | (CLKCON, 2) => {}
        (SWRST, 1) => {
            if value & RESET_ALL != 0 {
                *s = State {
                    table: s.table,
                    ..State::default()
                };
            }
        }
        (HOSTCTL, 1) => match value as u8 & sd::DMA_SELECT {
            0 => s.adma2 = false,
            sd::ADMA2_32 => s.adma2 = true,
            _ => return Err(Refused(Denied::Field, value)),
        },
        (ADMASYSADDR, 4) => {
            let control = table().windows[i]
                .control_pa
                .load(core::sync::atomic::Ordering::Relaxed);
            match s.table {
                Some((obj, _)) if value == control + obj => s.table_set = true,
                _ => return Err(Refused(Denied::Object, value)),
            }
        }
        (o, 4) if o == ADMASYSADDR + 4 && value == 0 => {}
        // The transfer mode and the command: a command starts here.
        (TRNMOD, 4) => {
            if value & TRNS_DMA != 0 && !(s.adma2 && s.table_set && s.synced) {
                return Err(Refused(Denied::Kind, value));
            }
        }
        _ => return Err(refused()),
    }
    Ok(())
}

/// `OBJECT` of kind `ADMA_TABLE` was made at control offset `obj`: the one table.
pub fn object(guard: &mut Guard, i: usize, obj: u64, shadow: Option<u64>) -> Result<(), Refused> {
    let s = &mut guard.slots[i].sdhci;
    let Some(shadow) = shadow.filter(|_| s.table.is_none()) else {
        return Err(Refused(Denied::Object, obj));
    };
    s.table = Some((obj, shadow));
    Ok(())
}

/// `SYNC` of the table at control offset `obj`: its first `n` entries copied once from the
/// shadow, checked (the last ends the table), each written whole.
pub fn sync(guard: &mut Guard, i: usize, obj: u64, n: u64) -> Result<u64, Refused> {
    let slot = &guard.slots[i];
    let Some((table_obj, shadow)) = slot.sdhci.table.filter(|t| t.0 == obj) else {
        return Err(Refused(Denied::Object, obj));
    };
    if n == 0 || n as usize > sd::ENTRIES {
        return Err(Refused(Denied::Field, n));
    }
    let data = slot.data(i);
    if !data.holds(data.start.saturating_add(shadow), n * 8) {
        return Err(Refused(Denied::Buffer, shadow));
    }
    let z = slot.zones(i);
    let sh = window(i) + abi::dmaguard::W_DATA + shadow as usize;
    let real = window(i) + abi::dmaguard::W_CONTROL + table_obj as usize;
    for k in 0..n as usize {
        // SAFETY: the shadow's `n` entries lie in the data zone (checked above), mapped here;
        // read once, then checked.
        let e = unsafe { core::ptr::read_volatile((sh + k * 8) as *const u64) };
        sd::entry(&e.to_le_bytes(), k + 1 == n as usize, &z).map_err(|d| Refused(d, e))?;
        // SAFETY: entry `k` of the table, a control object of `ENTRIES` entries; one 8-byte
        // write, so the controller never reads half of an entry.
        unsafe { core::ptr::write_volatile((real + k * 8) as *mut u64, e) };
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    guard.slots[i].sdhci.synced = true;
    Ok(n)
}

/// Window `i`'s driver ended (`DROP`): the controller is reset (DMA select back to SDMA, no
/// transfer in progress) before the next driver turns bus mastering back on.
pub fn release(i: usize) {
    if let Some(va) = crate::reg_va(i, 0, SWRST, 1) {
        crate::write_reg(va, 1, RESET_ALL);
    }
}
