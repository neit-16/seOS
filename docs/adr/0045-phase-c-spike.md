# ADR-45: spike: proven configurations, IOMMU, an MCS timer, Kani

**Status:** Accepted.

## Context

the plan asks four questions before the work goes on:
1. Which aarch64 configurations has seL4 proven: MCS or not, which platforms, which options?
2. Does seL4 support SMMUv3 on `qemu-arm-virt`?
3. Can MCS replace patch 5 (`KernelArmUserTimer`), on VirtualBox ARM too?
4. Kani or Verus?

## Findings

### 1. Proven aarch64 configurations

| | seL4 17.0.0 | seOS today |
|---|---|---|
| Configurations | `configs/AARCH64_*_verified.cmake`: `tx2`, `bcm2711`, `bcm2712`, `imx8mm`, `imx8mq`, `imx93`, `zynqmp` and other boards; "all Arm platforms supported by seL4 now have a verified configuration" (14.0.0). Not `qemu-arm-virt` | `qemu-arm-virt` (QEMU), the VirtualBox device tree |
| Mode | **Hypervisor support on** (`KernelArmHypervisorSupport`: the kernel at EL2) in every one. CHANGES calls "AArch64 without hypervisor support" unverified | EL1, no hypervisor |
| Other options | One core, `-O2`, no printing, fastpath, no SMMU, SMC calls allowed | One core, fastpath, no printing; six patches with their options on |
| MCS | `AARCH64_MCS_verified` exists (`tx2`, MCS). The functional correctness proof of **MCS on AArch64 is ongoing** (16.0.0; 17.0.0 reports no change). RISC-V 64 MCS is proven | Not MCS |

### 2. IOMMU

- The kernel has an SMMU**v2** driver only (`src/drivers/smmu/smmuv2.c`, `KernelArmSMMU`). It is off in every verified configuration.
- QEMU's `virt` machine offers SMMU**v3** only (`iommu=smmuv3`); VirtualBox ARM has none.
- So no VM seOS runs on can confine DMA through seL4 without new, unverified kernel code.

### 3. EL2 on the reference Mac

- `qemu-system-aarch64 -accel hvf -machine virt,virtualization=on` fails: "Nested virtualization not supported on this system" (`HV_NO_DEVICE`).
- With TCG (instructions emulated, much slower) EL2 works.
- VirtualBox ARM gives its guests EL1 only.

### 4. An MCS timer

- The manual (`parts/threads.tex`): a thread bound to a scheduling context with 0 extra refills runs periodically, and `seL4_Yield` "sacrifice[s] any remaining budget and block[s] until the next replenishment is ready", the start of its next period.
- So a timer thread in `devices` with a 2 ms period that yields can wake sleepers as patch 5 does today: the same 2 ms granularity, no kernel change, and it works wherever MCS runs.
- MCS programs the timer from `CNTFRQ`, which also makes patch 4 unnecessary. *Corrected in ADR-47: MCS converts µs to ticks with the platform's built-in 62.5 MHz, not `CNTFRQ`. Patch 4 still goes: `init` and `devices` scale the times they give the kernel.*
- **Not yet run:** an MCS kernel on HVF and VirtualBox (the earlier first task). *done; both pass every test (ADR-47).*

### 5. Kani or Verus

- Kani 0.68.0 is installed and already in `cargo xtask check` since it proves `resource::admit` (ADR-39), and its first run found a real overflow.
- Verus is not installed (a new host tool, P0), and needs its specs written in its own dialect of Rust.

## Decision

1. **Path B:**
   - seOS's MCS configuration follows `AARCH64_MCS_verified` option by option, except what the VMs force.
   - Patches 4 and 5 go with MCS.
   - Patches 1, 2, 3 and 6 stay: they are what the VMs' GIC, 8-bit ASIDs and HVC conduit need, and are offered upstream.
   - Every report gives the gap: patches carried, options that differ.
2. **The "assured" build:** the verified MCS options, hypervisor support on, no patch, on `qemu-arm-virt` under **QEMU TCG**. It can only be "the proven options on an unproven platform": `qemu-arm-virt` has no verified configuration, and a VM at EL2 needs TCG on this Mac. `docs/security/tcb.md` will say so. Faster hosts (newer Macs with nested virtualization, Linux with KVM) could run it under acceleration.
3. **DMA:** no SMMU on these VMs. `dmaguard` is the mechanism.
4. **The timer:** MCS's periodic scheduling context with `seL4_Yield` replaces patch 5, confirmed on HVF and VirtualBox before the IPC changes.
5. **Kani** for seOS's small, critical code: no new tool, and already in the checks.

## Consequences

- **The kernel proof does not reach seOS on these VMs:** no `qemu-arm-virt` configuration is verified, EL1 is unverified, and MCS on AArch64 is not proven yet. becomes a build with the proven options, and a recorded gap that shrinks.
- **Next:** the MCS boot on HVF and VirtualBox, then the IPC changes (reply objects) in `crates/server`.
