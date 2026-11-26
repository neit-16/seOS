# ADR-17: seL4 changes needed to run on VirtualBox ARM (Apple silicon)

**Status:** Accepted.

> **ADR-47:** with the MCS kernel, patches 4 and 5 are gone: `init` scales the times it gives the kernel by `CNTFRQ` instead of patch 4, and `devices`' timer thread replaces patch 5. Patch 6 was rebased onto patches 1–3 (the same change). Patches 1, 2, 3 and 6 remain.

## Context
Spike result on an Apple M1 (8 GB), macOS 15.5, VirtualBox 7.2.22 (ARMv8Virtual, EFI, 1 GiB) and QEMU 11.1.1 with HVF.
Unmodified seL4 17.0.0 (non-hyp, EL1, GICv3) boots on QEMU TCG but **not** on Hypervisor.framework guests:

| # | Symptom | Cause | Affects |
|---|---|---|---|
| 1 | `ERROR: kernel requires 16-bit ASIDs`, kernel halts | Hypervisor.framework guests on M1 report `ID_AA64MMFR0_EL1 = 0x10000f100001` (ASIDBits = 0, 8-bit ASIDs). The check is new in 17.0.0 (`check16BitASID`) | QEMU+HVF and VirtualBox |
| 2 | VirtualBox VM stops: `Assertion Failed ... gicDistWriteRegister offReg=0x7fc` | seL4 configures all `32 * (ITLinesNumber + 1)` = 1024 lines, including INTIDs 1020-1023, which have no registers. VirtualBox's GIC asserts; real GICs ignore it. Linux caps at 1020 | VirtualBox |
| 3 | VirtualBox VM stops: `Assertion Failed ... gicWriteSysReg u32Reg=0xc659` (`ICC_DIR_EL1`) | seL4's GICv3 driver always runs with `ICC_CTLR_EL1.EOImode = 1` (priority drop and deactivation split; deactivation on `IRQHandler_Ack`). VirtualBox (7.2.22 and current trunk) implements only `EOImode = 0` and fails on any `ICC_DIR_EL1` write | VirtualBox |

With all three worked around (diff of the spike experiment: [`0017-spike.diff`](0017-spike.diff)) the same image boots on both, and the earlier self-test passes:

| | VirtualBox ARM | QEMU + HVF | QEMU TCG (unmodified kernel) |
|---|---|---|---|
| RAM seen by init | 1020 MiB | 252 MiB | 252 MiB |
| `RESOURCE SELFTEST` | PASS | PASS | PASS |
| `boot_to_init_us` (counter starts with the VM) | 5,789,614 (about 5.7 s is UEFI firmware) | 9,546 | 21,582 |
| `init_ready_us` | 6,318,437 | 461,390 | 7,756,406 |

## Decision
Carry six small patches on seL4 17.0.0, applied by `xtask` to the pinned checkout. Every new option defaults to OFF, so the kernel behaves as upstream unless it is set:

1. `0001-gicv3-skip-special-intids.patch`: cap the distributor loop at 1020 lines. A spec fix that can go upstream as is.
2. `0002-gicv3-combined-eoi-option.patch`, option `KernelArmGicV3CombinedEOI`: `EOIR` drops priority and deactivates; an IRQ delivered to user space is masked in the distributor and unmasked on `IRQHandler_Ack`. That is exactly what seL4 already does for GICv2, so it reuses an existing, reviewed code path. On SMP it uses the existing remote mask path instead of remote deactivation.
3. `0003-aarch64-8bit-asid-option.patch`, option `KernelArmASID8Bit`: skip the 16-bit check, and make `ASIDPool_Assign` refuse ASIDs of 256 and above (`seL4_DeleteFirst`), so two VSpaces can never share TLB tags. In practice `init` uses the initial ASID pool only, which limits the system to 255 address spaces; that is far above the first release (5 system processes plus apps).
4. `0004-arm-timer-freq-from-cntfrq.patch`, option `KernelArmTimerFreqFromCNTFRQ`: compute the kernel tick from `CNTFRQ_EL0` at boot instead of the platform's compile-time 62.5 MHz. Hypervisor.framework guests count at 24 MHz, QEMU TCG at 62.5 MHz, so the fixed value made the tick 5.2 ms on HVF. With the patch the time slice is ~9 ms (5 ticks of 2 ms) on both HVF and VirtualBox, measured by the preemption test. A spec-conformant fix that can go upstream (non-MCS only; MCS computes timeouts from CNTFRQ already).
5. `0005-arm-user-timer.patch`, option `KernelArmUserTimer`: one shared wake-up deadline on the kernel's virtual timer tick, for user-space `sleep`. See the earlier spike below.
6. `0006-arm-smc-conduit-hvc.patch`, option `KernelArmSMCConduitHVC` (ADR-20): `seL4_ARM_SMC_Call` issues `hvc #0` instead of `smc #0`, because both VMs reach PSCI with HVC (their DTBs say `method = "hvc"`); an SMC from EL1 hangs the kernel under HVF. Used only for PSCI `SYSTEM_OFF`/`SYSTEM_RESET`, through the SMC cap that only `devices` holds.

We offer patches 1, 2 and 4 upstream to seL4. The verified-kernel guarantee does not apply to our configuration anyway (aarch64 non-MCS with these options is not a verified configuration).

## Rejected alternatives
- **QEMU/UTM instead of VirtualBox:** needs only patch 3, but drops the VirtualBox requirement (ADR-8).
- **Hypervisor-mode kernel (EL2):** Hypervisor.framework on M1 gives guests no EL2 (nested virtualization needs M3 and macOS 15).
- **Wait for VirtualBox:** `MaxSpi` is parsed but not implemented, and `ICC_DIR_EL1` is unhandled even on trunk; no date.
- **Back to x86_64:** needs an x86 host for VirtualBox; this M1 cannot run x86 guests.

## Consequences
- We maintain these patches until upstream takes them; every seL4 upgrade re-checks them. `xtask` refuses a `kernel/seL4` checkout that differs from upstream plus exactly these patches.
- The kernel's timer constant was 62.5 MHz (`qemu-arm-virt` default) while HVF guests count at 24 MHz, making the tick 5.2 ms; patch 4 fixed it.
- Edge-triggered IRQs are masked between delivery and `Ack`, as on GICv2; an edge arriving while masked stays pending and is delivered on unmask.
- `init` must never need more than 255 VSpaces. Verified in after 254 address spaces besides `init`, `ASIDPool_Assign` refuses and `spawn` returns `TooManyProcesses`.
- Patch 2 verified on both targets: three RTC interrupts delivered to user level and acked, and timer preemption of two never-blocking threads.

## earlier spike: a timer source for user-space `sleep`

The plan required a spike for a user-space timer, since the kernel at EL1 uses the virtual timer for its own tick. Results on the reference machine:

- **Physical timer** (`KernelArmExportPTMRUser`, EL0 access to `CNTP_*`, PPI 30): one-shot sleeps of 10/50/100 ms were accurate to ~1 ms on QEMU + HVF, **but crash VirtualBox at once** (`VERR_CPUM_RAISE_GP_0`): its ARM CPU has no EL1 physical timer, so the `CNTP_CTL_EL0` access traps. Rejected.
- **MCS kernel:** would give proper timeouts, but it is a different, unverified programming model and we built non-MCS. Out of scope for the first release.

**Decision (patch 5, `0005-arm-user-timer.patch`, option `KernelArmUserTimer`): implemented.** The kernel keeps one deadline and one notification; the timer tick (already running every 2 ms) signals the notification, with the notification cap's badge, when `CNTVCT` has passed the deadline, then clears it. The badge lets `devices` tell the wake-up apart from other signals on its bound notification. Registration is a new label `ARMIRQSetTimeout` on the `seL4_IRQControl` invocation (Now `init` moves its `IRQControl` cap to `devices`, the only holder) (deadline in a message register, notification as an extra cap), so no new syscall. The label is added to `object-api-arch.xml`, so its number depends on config; `crates/usertimer/build.rs` reads the number from the installed libsel4 headers at build time, so the Rust side stays in sync. The deadline granularity is the 2 ms tick, well inside the 10 ms sleep budget. Verified on both targets: 10/50/100 ms sleeps woke within ~1-2 ms (QEMU+HVF 11.8/52.3/102.4 ms; VirtualBox 11.4/50.5/100.9 ms). This is the only timer source that works on VirtualBox ARM, which has no user-accessible timer.

## Effect on simplicity, resources and speed
Keeps the VirtualBox target with no extra components. HVF runs init about 17x faster than TCG (`init_ready` 0.46 s vs 7.8 s), so speed budgets become measurable on the Mac.
