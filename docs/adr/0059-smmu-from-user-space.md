# ADR-59: The SMMU, driven from user space by `dmaguard`

**Status:** Accepted.

## Context

- **Today DMA is confined in software only** (ADR-51). `dmaguard` checks every address a driver asks its device to use. A device that DMAs on its own, or a bug in `dmaguard`'s checks, is not stopped.
- **ADR-45 looked for an IOMMU through seL4.** The kernel has an SMMU**v2** driver only, while QEMU's `virt` offers an SMMU**v3** and VirtualBox ARM has none. Its conclusion was "no IOMMU to use".
- **What ADR-45 did not consider:** an SMMU is a device. It has MMIO registers and tables in RAM, and the kernel need not know it exists. A trusted user-space process that alone holds its registers can program it.
- **The spike:**
  - QEMU 11.1.1 under Hypervisor.framework runs `virt,iommu=smmuv3`, at `0x9050000`. The PCIe node maps each requester ID to a StreamID (`iommu-map`).
  - QEMU's SMMU does stage 2 (`arm-smmuv3.stage=2`).
  - The whole suite passes with the SMMU present and disabled.

## Decision

- **`dmaguard` programs the SMMU.** It already decides every DMA of every driver. No new process; the kernel is unchanged, so the `--assured` build stays unpatched.
- **`sysinit`:**
  - finds the SMMU in the device tree (`arm,smmu-v3`);
  - maps its two register pages and `SMMU_PAGES` pages of contiguous RAM into `dmaguard`. They are made once and kept, so a restarted `dmaguard` sets the SMMU up again from scratch;
  - writes a device's StreamID into its driver's window when the driver takes it (`MAP_PCI`). On bus 0 the StreamID is the device's `bdf`.
- **The SMMU's setup:**
  - `GBPA.ABORT` first, so that DMA is blocked whenever the SMMU is off, and also if `dmaguard` dies.
  - A linear stream table for bus 0 (256 entries), every entry "abort", then a command queue and an event queue.
- **Each window's device:**
  - At each request of its driver, before anything reaches the device, `dmaguard` makes the device's entry from the window: a **stage-2 identity map** (device address = physical address) of exactly the driver's control and data zones.
  - The map is built by `dmacheck::smmu::build`: 2 MiB blocks where a zone covers one whole, 4 KiB pages elsewhere, at most `SMMU_TABLES` tables per window.
  - It is remade when the window changes and removed when the driver ends (`DROP`, which `sysinit` sends before the zones are freed). Every removal invalidates the entry (`CFGI_STE`) and the device's translations (`TLBI_S12_VMALL`), then waits for `CMD_SYNC`.
  - Drivers are unchanged.
- **Faults:** `dmaguard` reads the event queue after each request. A stage-2 fault of a window's device is reported to `sysinit` (`Denied::Iommu`, once per window and pass), which ends the driver, as for a refused request.
- **`dmaguard`'s checks stay.** Two layers on QEMU, and the only one on VirtualBox.
- **virtio:**
  - A virtio device bypasses QEMU's SMMU unless it is created with `iommu_platform=on` (modern devices only, `disable-legacy=on`), and then the driver must accept `VIRTIO_F_ACCESS_PLATFORM`.
  - seOS's virtio transport adds that bit whenever the device offers it; `virtio-drivers` does not ask for it.
  - With `--iommu`, virtio-net and virtio-rng are created that way. `devices` and `nic` already know the modern device IDs.
- **`cargo xtask <command> --iommu`** gives QEMU the SMMU (stage 2). The kernel's device tree is dumped with the same options.

## Rejected alternatives

| Alternative | Why not |
|---|---|
| An SMMUv3 driver in the kernel | seL4 has none; writing one means unverified kernel code and a patched kernel |
| Stage 1 | Needs context descriptors and per-device page tables in the CPU's format: more code for nothing more here |
| Dropping `dmaguard`'s checks where there is an SMMU | VirtualBox has no SMMU; the checks also catch a driver's bad request before the device acts on it, and say which one |
| A separate `iommu` process | A second process trusted with DMA, and a protocol between it and `dmaguard`, to keep them in step |

## Evidence

- **`dmacheck::smmu` (host tests):**
  - for every page of 256 MiB of RAM, an address translates if and only if it lies in a zone;
  - unaligned zones, zones beyond the input range, and too few tables are refused.
- **`dmatest smmu`** (test builds, `--iommu`). `sysinit` sets `Table::bypass`, and `dmaguard` (only when started with `selftest`) then lets `blk`'s next bad NVMe command through, as if its check had a bug. The command makes the disk controller write a page of `sysinit`'s:
  - With the SMMU: the SMMU stops the controller. The page is unchanged, `blk` is ended and starts again, and the suite passes.
  - **Control, without the SMMU:** the same command overwrote the page ("dmatest: FAIL", the log). So the test detects a missing SMMU.

## Not covered

- **virtio devices created without `iommu_platform=on`** (QEMU's default, and every machine run without `--iommu`) bypass the SMMU.
- **virtio-mmio cards** sit on the system bus, not behind the SMMU.
- **fw-cfg and ramfb** sit on the system bus, not behind the SMMU (QEMU only).
- **VirtualBox ARM** has no IOMMU; there `dmaguard` alone confines DMA.
- **Bus 0 only;** seOS puts every device there.

## Consequences

- **Trust:** `dmaguard` now also holds the SMMU, so a bug in it can open the SMMU. It was already trusted with all DMA, so the TCB grows by about 300 lines of SMMU code, not by a new party.
- **RAM:** `SMMU_PAGES` (74 pages, 296 KiB) of `sysinit`'s, only on machines with an SMMU.
- **Speed:** QEMU emulates every translation; the cost is measured in its measurements. It says nothing about a hardware SMMU.
