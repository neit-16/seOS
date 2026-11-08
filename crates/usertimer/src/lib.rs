//! `seL4_IRQControl_SetTimeout` (kernel patch 5, ADR-17): one-shot wake-ups on the kernel's
//! timer tick. Its label number depends on the kernel config, so `build.rs` reads it from the
//! installed libsel4 headers. Used by `init` (self-test) and `devices` (sleep).
#![no_std]

use sel4_sys::{seL4_CPtr, seL4_IPCBuffer, seL4_MessageInfo};

include!(concat!(env!("OUT_DIR"), "/label.rs"));

/// Signals `ntfn` (with its badge) once `CNTVCT` reaches `deadline`; `u64::MAX` cancels.
/// Returns the seL4 error code, 0 on success.
pub fn set_timeout(
    ipc: &mut seL4_IPCBuffer,
    irq_control: seL4_CPtr,
    deadline: u64,
    ntfn: seL4_CPtr,
) -> u64 {
    ipc.msg[0] = deadline;
    ipc.caps_or_badges[0] = ntfn;
    ipc.seL4_Call(irq_control, seL4_MessageInfo::new(SET_TIMEOUT, 0, 1, 1))
        .get_label()
}
