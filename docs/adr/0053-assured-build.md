# ADR-53: the assured build: seL4 without patches, in the verified MCS configuration

**Status:** Accepted.

## Context

- **The plan, point 4:** a build that runs the kernel **unpatched**, in a configuration on seL4's verified list; the VirtualBox build may stay patched, with fewer patches, and those offered upstream.
- **ADR-45:** every verified aarch64 configuration runs the kernel at EL2 (hypervisor support on). The reference Mac (M1) gives Hypervisor.framework guests no EL2, so the assured build runs on QEMU **TCG**. No verified configuration exists for `qemu-arm-virt`; MCS on AArch64 is still being proven (seL4 17.0.0).
- **The usual build** carries four patches (ADR-17): 1 (GICv3 special INTIDs), 2 (combined EOI), 3 (8-bit ASIDs), 6 (PSCI through HVC). They exist for Hypervisor.framework's and VirtualBox's GIC, ASIDs and PSCI conduit.
- **Decision:** the patches are not sent upstream in this change.

## Decision

### `cargo xtask <build|test|...> --assured`
- **Kernel source:** the pinned seL4 17.0.0 commit, exported with `git archive` into `target/assured/seL4`: none of `kernel/patches`.
- **Configuration:** `kernel/assured.cmake` loads `kernel/config.cmake`, then sets every option of `configs/include/AARCH64_verified_include.cmake` and `configs/AARCH64_MCS_verified.cmake` (besides its platform, `tx2`): hypervisor support, `KernelVerificationBuild`, `-O2`, 16 domains, at most 50 bootinfo untypeds, SError ignored, MCS, no SMMU, SMC calls allowed. The patches' options are unset.
- **Machine:** QEMU `virt` with `virtualization=on` (the kernel at EL2), TCG, `cortex-a72`, **768 MiB**: with hypervisor support seL4's `qemu-arm-virt` keeps RAM's first 512 MiB for a guest VM (`overlay-reserve-vm-memory.dts`); seOS gets the usual 256 MiB after it.
- **Everything apart:** kernel, libsel4, the cargo target (all of user space is rebuilt against the hypervisor-mode libsel4) and the boot image live in `target/assured/` and `target/qemu-768m-assured/`; the usual build is never rebuilt by it.
- **Under TCG** the test steps' timing limits (a key's echo, ping) are ×10 (`tcg_factor`); what they check still runs.

### What differs from the verified configuration

| | Verified (`AARCH64_MCS_verified`) | Assured build | Why |
|---|---|---|---|
| Kernel patches | none | **none** | |
| Platform | `tx2` (a board) | `qemu-arm-virt` | seOS runs on VMs only; no verified VM platform |
| `KernelRootCNodeSizeBits` | 12 (default) | 15 | `init` holds a slot for every frame a program maps (ADR-39) |
| `KernelArmExportVCNTUser` | off (default) | on | programs read the virtual counter for the time; MCS has no "get time" call |
| `KernelBootThreadTimeSlice` | 5 ms (default) | 10 ms | `init`'s round-robin slice, as other threads get |

Everything else (the patches' options aside) is what the usual build has: one core, fastpath, no printing, MCS.

### The usual build (QEMU HVF, VirtualBox)
Unchanged: EL1, patches 1, 2, 3 and 6. The gap to the verified configuration: those four patches, EL1 instead of EL2, and the three options above.

## What the assured build showed

`cargo xtask test --headless --assured`:

| Session | Result |
|---|---|
| Boot, self-tests and the demo session (SSH, SFTP, wasi-testsuite on both engines, AOT, WASI 0.2 components, packet filters, module crashes, driver crashes and restarts, `dmatest`, mDNS) | PASS |
| Disk check on the host, power button, power cut, power cut during writes, panic | PASS |
| UEFI boot (EDK2 firmware) | **PASS**. It had failed: `devices` faulted on its GPIO page (FSR `0x92000010`, an external abort). With firmware and ACPI, QEMU makes an ACPI GED instead of the PL061 the built-in device tree describes; under TCG reading there aborts, under Hypervisor.framework it reads 0, so the usual build passed without a power button. The test boots QEMU's UEFI path with `acpi=off` |

- seOS needs **no kernel change** to run: an unpatched seL4 17.0.0 at EL2 boots it.
- **What had to change in seOS's tests, not its code:**
  - the address-space limit test (`proctest::asid_limit`) expected patch 3's 255 ASIDs; the unpatched kernel gives one pool of 512: it accepts either;
  - the self-tests' time-slice bound went from 15 to 20 ms (TCG measured 15.05; a missing `CNTFRQ` scaling gives about 26);
  - the SQLite kill test met a journal SQLite leaves when killed before its first journal sync (not hot: zero magic); the test now lets the next write take it over (`wasi.rs`).
- **PSCI** reaches QEMU through SMC at EL2, as QEMU's `virt` with `virtualization=on` advertises: patch 6 is not needed there.
- Speed is not comparable (TCG emulates the CPU): the boot test took 724 s against about 320 s on HVF.

## Consequences

- **What the proof covers:** still not seOS on these VMs. The assured build is "the verified options and no patch on an unverified platform", and MCS on AArch64 is not proven yet. `docs/security/tcb.md` says so.
- **What it buys:** seOS's user space depends on no kernel change; the patches only adapt the kernel to Hypervisor.framework and VirtualBox. If those hosts gain EL2 (M3 and newer Macs with nested virtualization, Linux with KVM), the assured kernel could run there accelerated.
- **Cost:** TCG is several times slower; the assured build is a test configuration, not for use.
