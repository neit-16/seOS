# ADR-17: Three seL4 changes needed to run on VirtualBox ARM (Apple silicon)

**Status:** Accepted.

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
Carry three small patches on seL4 17.0.0 (40 added and 8 changed lines), applied by `xtask` to the pinned checkout. Both new options default to OFF, so the kernel behaves as upstream unless they are set:

1. `0001-gicv3-skip-special-intids.patch`: cap the distributor loop at 1020 lines. A spec fix that can go upstream as is.
2. `0002-gicv3-combined-eoi-option.patch`, option `KernelArmGicV3CombinedEOI`: `EOIR` drops priority and deactivates; an IRQ delivered to user space is masked in the distributor and unmasked on `IRQHandler_Ack`. That is exactly what seL4 already does for GICv2, so it reuses an existing, reviewed code path. On SMP it uses the existing remote mask path instead of remote deactivation.
3. `0003-aarch64-8bit-asid-option.patch`, option `KernelArmASID8Bit`: skip the 16-bit check, and make `ASIDPool_Assign` refuse ASIDs of 256 and above (`seL4_DeleteFirst`), so two VSpaces can never share TLB tags. In practice `init` uses the initial ASID pool only, which limits the system to 255 address spaces; that is far above the first release (5 system processes plus apps).

We offer patches 1 and 2 upstream to seL4. The verified-kernel guarantee does not apply to our configuration anyway (aarch64 non-MCS with these options is not a verified configuration).

## Rejected alternatives
- **QEMU/UTM instead of VirtualBox:** needs only patch 3, but drops the VirtualBox requirement (ADR-8).
- **Hypervisor-mode kernel (EL2):** Hypervisor.framework on M1 gives guests no EL2 (nested virtualization needs M3 and macOS 15).
- **Wait for VirtualBox:** `MaxSpi` is parsed but not implemented, and `ICC_DIR_EL1` is unhandled even on trunk; no date.
- **Back to x86_64:** needs an x86 host for VirtualBox; this M1 cannot run x86 guests.

## Consequences
- We maintain these patches until upstream takes them; every seL4 upgrade re-checks them. `xtask` refuses a `kernel/seL4` checkout that differs from upstream plus exactly these patches.
- The kernel's timer constant is still 62.5 MHz (`qemu-arm-virt` default) while HVF guests count at 24 MHz: the kernel tick becomes about 5.2 ms instead of 2 ms. Harmless for now; a fourth patch or a per-platform value is needed before MCS or time-slice tuning.
- Edge-triggered IRQs are masked between delivery and `Ack`, as on GICv2; an edge arriving while masked stays pending and is delivered on unmask.
- `init` must never need more than 255 VSpaces. Verified in after 254 address spaces besides `init`, `ASIDPool_Assign` refuses and `spawn` returns `TooManyProcesses`.
- Patch 2 verified on both targets: three RTC interrupts delivered to user level and acked, and timer preemption of two never-blocking threads.

## Effect on simplicity, resources and speed
Keeps the VirtualBox target with no extra components. HVF runs init about 17x faster than TCG (`init_ready` 0.46 s vs 7.8 s), so speed budgets become measurable on the Mac.
