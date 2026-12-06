//! One-shot timers on MCS (ADR-47), in place of kernel patch 5: a thread whose
//! scheduling context's period is the time left until the deadline. Armed, it yields: MCS lets
//! it run again only at its next replenishment, one period after the context was configured.
//! It then signals, if the deadline (in memory its owner shares) has come; else it yields again.
//! No kernel change, no periodic tick. Used by `devices` (sleeps, alarms) and `init`'s self-test.
#![no_std]

use core::sync::atomic::{AtomicU64, Ordering};

use sel4_sys::{seL4_CPtr, seL4_IPCBuffer, seL4_MessageInfo};

/// qemu-arm-virt's timer frequency, built into the kernel: MCS turns µs into ticks with it.
const KERNEL_TIMER_HZ: u128 = 62_500_000;

/// The µs to give the kernel for at least `us` real µs, the counter running at `hz` (`CNTFRQ`;
/// 24 MHz on Hypervisor.framework): MCS converts with `KERNEL_TIMER_HZ` (ADR-47). Rounded up,
/// so a timer never fires early.
pub fn kernel_us(us: u64, hz: u64) -> u64 {
    (us as u128 * hz as u128).div_ceil(KERNEL_TIMER_HZ) as u64
}

/// The timer thread's CPU budget each period, at least: enough to get in and out of the kernel.
pub const BUDGET_US: u64 = 200;

/// Woken this close before its target (the kernel releases up to its timer precision early),
/// the thread waits it out instead of yielding a whole period again.
const SPIN_US: u64 = 200;

/// How late the thread has fired at most, in counter ticks: the kernel releasing it late (its
/// timer interrupt missed) shows here; `devices` reports it (`devices::TIMER_LATE`).
pub static LATE: AtomicU64 = AtomicU64::new(0);

/// How often the thread, woken for a target not yet come, yielded another period
/// (`devices::TIMER_RESCUES`, high half).
pub static REYIELDS: AtomicU64 = AtomicU64::new(0);

/// The longest period armed at once: the kernel refuses periods over an hour
/// (`KernelStaticMaxPeriodUs`); a later deadline takes several.
const MAX_WAIT_US: u64 = 30 * 60 * 1_000_000;

fn frequency() -> u64 {
    let hz: u64;
    // SAFETY: CNTFRQ_EL0 is readable from EL0 whenever the counter is.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    hz
}

fn counter() -> u64 {
    let ticks: u64;
    // SAFETY: the kernel lets EL0 read the virtual counter (KernelArmExportVCNTUser).
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks) };
    ticks
}

/// The timer thread's code. Signalled on `arm`, it yields until `target` (counter ticks;
/// `u64::MAX`: none) has come, then clears it and signals `fire`. Its owner sets `target` and
/// configures its scheduling context ([`Timer::arm`]). Registers only: no IPC buffer, no TLS,
/// a small stack.
pub extern "C" fn thread(arm: seL4_CPtr, fire: seL4_CPtr, target: &'static AtomicU64) -> ! {
    let spin = frequency() * SPIN_US / 1_000_000;
    loop {
        sel4_sys::seL4_WaitWithMRsWithoutIPCBuffer(arm, None, None, None, None);
        // The target the thread last yielded for: woken again for it, it came too early.
        let mut yielded_for = u64::MAX;
        loop {
            let t = target.load(Ordering::Acquire);
            if t == u64::MAX {
                break;
            }
            let mut now = counter();
            while now < t && t - now <= spin && target.load(Ordering::Acquire) == t {
                core::hint::spin_loop();
                now = counter();
            }
            if now >= t {
                LATE.fetch_max(now - t, Ordering::Relaxed);
                // Not if the owner set another target meanwhile.
                if target
                    .compare_exchange(t, u64::MAX, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let signal = seL4_MessageInfo::new(0, 0, 0, 0);
                    sel4_sys::seL4_SendWithMRsWithoutIPCBuffer(
                        fire, signal, None, None, None, None,
                    );
                }
                break;
            }
            if t == yielded_for {
                REYIELDS.fetch_add(1, Ordering::Relaxed);
            }
            yielded_for = t;
            // Until the next replenishment: one period after the context was configured.
            sel4_sys::seL4_Yield();
        }
    }
}

/// A timer thread, from its owner's side: caps in the owner's CSpace, the shared target.
pub struct Timer {
    pub sched_control: seL4_CPtr,
    pub sc: seL4_CPtr,
    pub tcb: seL4_CPtr,
    pub arm: seL4_CPtr,
    pub target: &'static AtomicU64,
    /// `CNTFRQ`.
    pub hz: u64,
}

impl Timer {
    /// Signals `fire` once the counter reaches `deadline` (never before), or at most 30 minutes
    /// from now: returns the target armed, which the owner arms again after. The context is
    /// unbound while configured: configured while the thread waits for a replenishment, it
    /// would keep the old wake-up time.
    pub fn arm(&self, ipc: &mut seL4_IPCBuffer, deadline: u64) -> Result<u64, u64> {
        let now = counter();
        let max = MAX_WAIT_US as u128 * self.hz as u128 / 1_000_000;
        let target = deadline.min(now.saturating_add(max as u64));
        let us =
            ((target.saturating_sub(now)) as u128 * 1_000_000).div_ceil(self.hz as u128) as u64;
        // Half the period. A thread that overruns its budget is put off by a whole period, and
        // the period is the whole wait; it overruns when the host takes the vCPU away while it
        // runs (charged as its time). 200 µs gave a 116 s wait 116 s late.         // 5 ms still gave 8 s (VirtualBox) and 18 s (QEMU) under host load. Half the wait
        // needs a host stall as long to go late. The thread runs microseconds a period (its
        // spin is under `SPIN_US`), so a large budget takes no CPU from anyone.
        let budget = (us / 2).max(BUDGET_US);
        let period = kernel_us(us.max(2 * budget), self.hz);
        self.target.store(target, Ordering::Release);
        let check = |e: u32| if e == 0 { Ok(()) } else { Err(e as u64) };
        check(ipc.seL4_SchedContext_Unbind(self.sc))?;
        check(ipc.seL4_SchedControl_ConfigureFlags(
            self.sched_control,
            self.sc,
            kernel_us(budget, self.hz),
            period,
            0,
            0,
            0,
        ))?;
        check(ipc.seL4_SchedContext_Bind(self.sc, self.tcb))?;
        ipc.seL4_Signal(self.arm);
        Ok(target)
    }

    /// No signal until armed again.
    pub fn disarm(&self) {
        self.target.store(u64::MAX, Ordering::Release);
    }
}
