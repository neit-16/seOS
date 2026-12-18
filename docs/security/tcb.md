# What seOS trusts, and what is proven

Which parts of seOS are proven, which are checked by a tool, and which only tested. This page answers it for v0.4.0. Numbers are code lines (non-blank, non-comment), counted as `cargo xtask budget` counts them.

## The short answer

| Part | Proven? | How it is trusted |
|---|---|---|
| seL4 kernel, usual build (QEMU HVF, VirtualBox) | **No.** EL1, `qemu-arm-virt` and the VirtualBox board are outside every verified configuration, MCS on AArch64 is still being proven, and seOS carries 4 small patches | seL4's proofs for other configurations, the patches' review, every test |
| seL4 kernel, assured build (`--assured`, QEMU TCG) | **No, but closest:** no patch, the options of `AARCH64_MCS_verified` (EL2, MCS), on a platform with no verified configuration; 3 options differ (ADR-53) | as above; seOS needs no kernel change to run |
| `init` (root task) | No | tests, self-tests; one property proven with Kani |
| `sysinit` | No | tests |
| `dmaguard` and its checks | Partly: 4 properties of `dmacheck` proven with Kani | tests, the "bad driver" test (`dmatest`) |
| drivers, `devices`, `ui`, `fs`, `net` | No | tests, fuzzing (`fuzz`), `chaos` |
| WebAssembly modules and programs | Not trusted | contained by seL4 capabilities, `sandbox`, CPU budgets (MCS) |

## The kernel

- **seL4 17.0.0, MCS.** One configuration file, `kernel/config.cmake`.
- **Usual build:** EL1 (Hypervisor.framework gives guests no EL2), four patches, all options off by default upstream:

| Patch | Lines | Why |
|---|---|---|
| 1 GICv3 special INTIDs | +4 | VirtualBox's GIC asserts on INTIDs 1020–1023 |
| 2 GICv3 combined EOI | +21 −6 | VirtualBox implements no `ICC_DIR_EL1` |
| 3 8-bit ASIDs | +13 −2 | Apple M1 guests have 8-bit ASIDs |
| 6 PSCI through HVC | +12 | both VMs reach PSCI with HVC at EL1 |

  Not sent upstream yet. Patches 4 and 5 went with MCS (ADR-47).
- **Assured build** (ADR-53): no patch; hypervisor support, `KernelVerificationBuild`, `-O2`, 16 domains, 50 bootinfo untypeds, SError ignored, MCS, as `AARCH64_MCS_verified`. It differs in: the platform (`qemu-arm-virt`), `KernelRootCNodeSizeBits` 15, `KernelArmExportVCNTUser` on, `KernelBootThreadTimeSlice` 10 ms. Results: see the earlier report.
- **What this means:** the proof does not cover seOS on these VMs. If seL4 finishes MCS on AArch64 and verifies a configuration close to the assured one, seOS can run it unchanged.

## The root task and `sysinit`

| | Lines | Holds |
|---|---|---|
| `init` | 3,916 (`root_task_loc`; gate 4,000) | every untyped region, IRQControl, the ASID pool, SchedControl, the SMC cap until `devices` takes it; every process's CNode, VSpace, TCB, scheduling context |
| `sysinit` (ADR-54) | 1,993 | copies of the servers' CNodes, VSpaces, TCBs and endpoints; device frames, IRQ handler copies and DMA memory from `init`; the ECAM pages (it writes PCI command registers); `dmaguard`'s window table |
| `crates/caps`, `crates/resource` | 187, 1,074 | the allocator and mapping code both use |

- **The plan's goal was a root task of 2,500 lines.** `sysinit` (ADR-54) moved the servers' start, their devices, DMA and `dmaguard`'s windows into `sysinit`: 5,221 → 3,923. The maintainer set the gate at 4,000. What remains in `init` beyond mechanism: the service table and the restart rules (next to move, about −350 lines), the programs' and servers' sessions.
- **Moving code to `sysinit` did not shrink what must be trusted.** `sysinit` can map device memory and program DMA through `dmaguard`: compromised, so is the system. It does keep device-tree and PCI parsing out of the root task, and the root task calls no server.
- **Proven with Kani:** `resource::admit`: a request the allocator admits never eats into the system reserve (`admitted_requests_keep_the_reserve`).

## Device access

| Process | Lines | Device access | DMA |
|---|---|---|---|
| `dmaguard` | 1,665 (+ `dmacheck` 863) | the guarded devices' registers, read-write; their control zones; the SMMU's registers and tables (ADR-59) | it writes what aims DMA, after checking it; on QEMU it also maps each device's zones in the SMMU |
| `blk` + `drivers/nvme`, `sdhci` | 335 + 358 + 373 | NVMe or SD host controller registers, read-only | through `dmaguard`, into the disk region |
| `nic` + `drivers/virtio-net`, `e1000` | 401 + 472 + 351 | virtio or Intel 82574L/82576 registers, read-only | through `dmaguard`, into its region |
| `usb` + `drivers/xhci`, `usb-hid` | 635 + 1,196 + 329 | xHCI registers, read-only | through `dmaguard` |
| `ui` + `drivers/ramfb`, `fw-cfg`, `pl011` | 2,430 + 40 + 108 + 101 | the PL011; `fw_cfg` only through `dmaguard` (desktop) | none of its own |
| `devices` | 906 | RTC, GPIO, the ECAM (bus 0), virtio-rng through `dmaguard`; on QEMU the i6300esb watchdog's registers (it does no DMA); the SMC cap (power off, reset) | through `dmaguard` |
| `fs`, `net` | 2,768, 4,058 | none | none (they use the regions the drivers fill) |

- **An IOMMU on QEMU only** (`--iommu`, ADR-59); VirtualBox has none (ADR-45). `dmaguard` is the mechanism on both (ADR-51). Without the IOMMU, a device can still DMA anywhere if its driver could write its registers; drivers map them read-only, `dmaguard` writes for them.
- **Proven with Kani** (`dmacheck`): a virtio descriptor, an NVMe command, an xHCI transfer and an xHCI input context that pass the checks only name memory inside the driver's data zone.
- **Tested:** `dmatest nic|blk|usb` has each driver aim its device outside its zone; `dmaguard` refuses, the driver is ended, the page stays unchanged (QEMU and VirtualBox suites).

## What is only tested

- Everything above not marked proven: `init`'s process, session and memory code, `sysinit`, the drivers, `fs` (ext3 journal: power-cut tests), `net` (TLS, firewall: fuzzing), the WebAssembly engines (`wasi-testsuite`, `fuzz-engines`).
- **Time isolation** (MCS): the `hog` test (a high-priority loop; a key still reaches the screen within 16 ms) and `chaos`. Experimental evidence, not proof.
- **Recovery:** `chaos 8` (a service, driver or module crashed every 5 minutes for 8 hours, no data error).

## Not done from the plan

- Kani for the CPU budget configuration (total ≤ 100 %), the root task's capability granting, and the `/etc/services` and `/etc/firewall` parsers.
- `root_task_loc` ≤ 2,500.
- Patches upstream: `wasmi`'s is in (2.0.3); the `sunset` and `smoltcp` ones are not (`docs/deps.md`).
