# ADR-58: The caches around DMA

**Status:** Accepted.

## Context

- **Every RAM mapping is cacheable** (`caps::map`): queues, descriptor rings, buffers, `fs`'s cache. QEMU and VirtualBox emulate devices on the host's CPUs, which share the guest's caches, so DMA has always seen what the CPU wrote, and the CPU what the device wrote.
- **A real SoC may not snoop.** There a device reads memory, not a dirty line still in the CPU's cache, and the CPU may read a stale line after the device wrote memory.
- **How the CPU can act:**
  - `dc cvac` / `dc civac` from user mode only with `SCTLR_EL1.UCI`, which seL4 sets only without hypervisor support (`head.S`). The assured build has hypervisor support (ADR-53).
  - seL4's invocations `seL4_ARM_VSpace_Clean_Data` and `..._CleanInvalidate_Data` work in every build. They need a VSpace cap, and the range must lie within one mapped page.
- **Uncached mappings for queues** (as Linux's coherent allocations): seL4 maps uncached pages as `Device-nGnRnE` (`vspace.c`), where unaligned accesses and `dc zva` (in `memset`) fault. A kernel patch for `Normal-NC` would undo ADR-53's unpatched build.
- **Who writes what** (ADR-51): the driver writes shadows and data buffers in its data zone. `dmaguard` writes the real queues and tables in the control zone, which the driver maps read-only. The device writes completion queues, event rings and written-back descriptors in the control zone, and received data in the data zone.

## Decision

- **`libos::dma`:**
  - `to_device(va, len)` cleans, before a device reads what the CPU wrote.
  - `from_device(va, len)` cleans and invalidates, before a device writes and again before the CPU reads what it wrote. Clean-and-invalidate, not invalidate: it needs no write right (the control zone is read-only in drivers) and loses no dirty line beside the buffer.
  - Both make one seL4 call per page, on `abi::CAP_VSPACE_SELF`. An error is a bug: it panics, so it shows in the tests.
- **`CAP_VSPACE_SELF` (slot 31):**
  - `sysinit` copies each process's own VSpace there when it opens a `dmaguard` window (drivers), and into `dmaguard`.
  - Without frame or page table caps, a VSpace cap maps nothing: it only allows the cache operations (and `Unify_Instruction`, which code signing does not rely on: `init` loads code).
- **`dmaguard`:**
  - Objects are zeroed, then cleaned and invalidated: a later eviction cannot write zeros over what the device writes.
  - Each `SYNC` marks the synced object's pages, plus what it wrote beside it: NVMe's PRP lists, xHCI's input contexts, the scratchpad array and ERST. The marked pages are cleaned before the reply.
  - A doorbell is always a later request (also in a `BATCH`), so the device never sees a queue still in the cache.
  - It invalidates the identify page and the admin completion queue before reading them.
- **Drivers**, through two methods of their `Guard` trait (`clean`, `clean_invalidate`; servers implement them with `libos::dma`):

  | Driver | Before the device reads | Before the CPU reads |
  |---|---|---|
  | NVMe (`blk`) | write pages (`blk`, all disk drivers) | read pages before and after (`blk`), each completion entry, identify |
  | SDHCI (`blk`) | write pages (`blk`) | read pages (`blk`); completion is a register |
  | e1000e, igb (`nic`) | each frame sent | each written-back descriptor, each frame received |
  | xHCI (`usb`) | OUT data, control stages | each event TRB, reports, IN data, control stages |

- **Skipped on coherent DMA**, as Linux does:
  - `sysinit` reads `dma-coherent` on the PCIe host bridge's node (`pci-host-ecam-generic`), which QEMU's and VirtualBox's device trees carry.
  - It then starts the drivers with a window and `dmaguard` with the argument `dma-coherent`. `libos::dma::configure` reads it, and `to_device` and `from_device` return at once. `sysinit` logs `dma: PCIe is dma-coherent, cache operations skipped`.
  - **The test suites' build** (debug with self-tests: `test`, `vbox-test`) gets `dma-ops` from `init` and runs the operations on every path anyway, so that they stay tested. `bench` and `budget` (release) measure what users get.
- **Not done:**
  - **virtio** (`nic`, `devices`' random numbers): a virtio device is a hypervisor's, on the CPUs that share the guest's caches.
  - **QEMU's fw-cfg and ramfb**: they exist only in QEMU.

## Rejected alternatives

- **User-mode cache instructions:** no `UCI` in the assured build; two code paths.
- **Uncached queues:** `Device-nGnRnE` faults on unaligned accesses and `dc zva`; `Normal-NC` needs a kernel patch.
- **Page invocations (`seL4_ARM_Page_Clean_Data`):** a frame cap per page, which drivers do not hold (`fs`'s cache pages are not theirs). The VSpace invocation is the same kernel operation (`doFlush`).
- **Cleaning the whole control zone at each doorbell:** up to 64 calls per request.

## Consequences

- **Not verifiable on VMs.** QEMU (TCG or Hypervisor.framework) and VirtualBox emulate devices coherently: a missing call changes nothing there.
- **What the tests do show:** the calls are made on every path the suites run (NVMe, SD card, e1000e, igb, xHCI, USB pipes), they succeed (no range or rights error), and on Apple silicon under Hypervisor.framework they run the real instructions.
- **The cost, when they run** (`bench 3`, the same evening on the same Mac: before ADR-58, always run, skipped): NVMe read 1,302 → 1,047 MB/s (−20%), `fs` read 2,873 → 1,276 (−56%), `fs` write 513 → 434 (−15%); network, IPC and spawn unchanged. Skipped: 1,461, 2,846, 518, as before ADR-58. On a non-coherent SoC the cost is the price of correct data.
- **A device tree that wrongly says `dma-coherent`** gives stale data; one that leaves it out only costs speed.
- **A driver that polls memory the device writes** must invalidate on each poll. Every poll here does: completion entries, event TRBs, written-back descriptors.

## Effect on simplicity, resources and speed

- One module of about 50 lines in `libos`, two methods per `Guard` trait, a page mask in `dmaguard`.
- One seL4 call per page of each transfer, and per completion read: measured in the earlier report.
