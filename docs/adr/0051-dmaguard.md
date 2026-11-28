# ADR-51: `dmaguard`, DMA confined without an IOMMU

**Status:** Proposed.

## Context

- **The hole** (`docs/security/known-limits.md`): a process that programs a device for DMA can make it read or write any physical memory, the kernel's included. Five do: `nic` (virtio-net), `blk` (NVMe), `usb` (xHCI), `devices` (virtio-rng) and `ui` (fw-cfg DMA, to set up `ramfb`, QEMU only).
- **No IOMMU to use** (ADR-45): seL4 has an SMMUv2 driver only, QEMU's `virt` offers SMMUv3 only, VirtualBox ARM has none.
- **Decision:** where there is no IOMMU, a software mechanism. **Decision:** `dmaguard` as a 10th system process, and all five DMA users behind it.
- **How a device finds a DMA address.** Only through memory or registers that software filled in:
  - **registers that hold an address:** NVMe `ASQ`/`ACQ`; virtio queue addresses; xHCI `DCBAAP`, `CRCR`, `ERSTBA`, `ERDP`; fw-cfg's DMA address register;
  - **structures the device reads addresses from:** virtio descriptors, NVMe submission entries and PRP lists, xHCI TRBs, contexts, DCBAA, ERST and scratchpad array, fw-cfg's access record;
  - **MSI:** an MSI or MSI-X message is a DMA write to an address in PCI configuration space or in a BAR.
- A driver that can write none of these can only make the device DMA where `dmaguard` agreed.

## Decision

### Two zones per driver
- **Data zone:** the driver's DMA region as today, mapped read-write in the driver. It holds buffers (packets, blocks, USB transfers) and the driver's **shadow** copies of its rings and contexts. A device may read and write it; it never reads an address from it, because no address `dmaguard` accepts points to a structure there.
- **Control zone:** new, made by `init` for each driver, mapped read-write in `dmaguard` and **read-only** in the driver. It holds every structure a device reads addresses from or writes completions into: the real rings, contexts, PRP lists, DCBAA, ERST, scratchpad array, fw-cfg's access record; and the completion queues (virtio used rings, NVMe completion queues, the xHCI event ring), which the driver reads in place.

### Registers and configuration space
- Drivers map their BARs **read-only** (`MAP_PCI` with read rights). Reads keep their speed; a write goes through `dmaguard` (`REG_WRITE`: BAR, offset, width, value).
- `dmaguard` keeps one table per device class: each register range is **free** (status, port control, interrupt enables, doorbells of completion queues), **address** (checked: must be the physical address of a control object of this driver, of the right kind) or **denied** (MSI-X table and pending-bit pages; everything not listed). Unknown means denied.
- PCI configuration space: drivers get the page read-only (virtio finds its registers through capabilities). Writes go through `dmaguard`: only the command register's memory-space and interrupt-disable bits. `BUS_MASTER` stays `init`'s (ADR-24); MSI capabilities and BARs cannot be written.

### Control objects
- A driver asks `dmaguard` for each structure (`OBJECT`: kind, entries; kinds per class, e.g. virtio descriptor table, NVMe submission queue, xHCI transfer ring, input context). `dmaguard` cuts it from the control zone and returns its offset and physical address. The driver puts that address into registers, commands and contexts; `dmaguard` accepts an address only if it is the start of an object of this driver, of the kind the field needs.

### Shadow and sync
- The driver writes ring entries (and input contexts) into its shadow in the data zone, at the same layout as the real object, then calls `SYNC` (object, first entry, count; plus completion-queue heads to report). `dmaguard` copies each entry **once** into its own memory, checks it, writes it into the real object and rings the doorbell. One IPC per batch, as the plan priced.
- Checks per entry: every buffer address and length inside the driver's data zone; every structure address a control object of the right kind; opcodes on an allowlist per class (what seOS's drivers send today; others refused, since their fields may hold addresses).
- A check that fails refuses the whole `SYNC`, logs `dmaguard: <driver>: <what>`, and `dmaguard` asks `init` to kill the driver; `svcmgr`/`init` start it again (ADR-46, ADR-48, ADR-49).

### Per class
- **virtio** (`nic`, `devices`'s rng; PCI and MMIO transports): `drivers/virtio-net`'s `Transport` writes through `dmaguard`; its `Hal` hands out shadow pages for descriptor table and available ring, control pages for the used ring. `SYNC` copies new available entries and the descriptors they reach, then notifies if the device asks (`dmaguard` reads the real used ring's flags).
- **NVMe** (`blk`): submission queues shadowed; a PRP list behind PRP2 copied into the control page of PRP lists, at its command id; admin opcodes Identify, Create and Delete I/O queue; I/O opcodes Read, Write, Flush on namespace 1. The admin queue's size and addresses are checked when `CC.EN` is set (64-byte and 16-byte entries only); submission tail doorbells are `dmaguard`'s, completion head doorbells free.
  - **The block size is the controller's word, never the driver's.** An I/O command's length is (blocks) × 2^LBADS: a driver claiming smaller blocks than the disk's would have the device move more than was checked. `dmaguard` reads LBADS from the identify page (a control object the controller wrote) when the last Identify it showed was namespace 1's; otherwise I/O is refused.
- **xHCI** (`usb`): command and transfer rings shadowed (link TRBs only to the start of the same ring); input contexts copied and checked on Address Device, Configure Endpoint, Evaluate Context (dequeue pointers: transfer rings of this driver, no streams); the DCBAA shadowed (entry 0: the scratchpad array; the others: output contexts); output contexts and the event ring control objects read in place; ERST and scratchpad made by `dmaguard`.
  - **64-bit address registers** (`CRCR`, `DCBAAP`, `ERSTBA`, `ERDP`) are written as two halves (VirtualBox, ADR-24): `dmaguard` keeps the low half and writes both once the high half comes and the whole address is checked. `ERSTSZ` at most 1 (the one segment `dmaguard` describes).
  - **Doorbells are free**: a TRB not shown by `SYNC` has the wrong cycle bit in the real ring, so the controller does not run it. A reused ring is cleared first.
- **ramfb** (`ui`, through fw-cfg): `ramfb`'s record holds the framebuffer's physical address, which the display then reads. `ui` asks `RAMFB_SHOW` (offset in its framebuffer, width, height): `dmaguard` checks the framebuffer lies in `ui`'s framebuffer (its data zone), writes the record through fw-cfg's DMA interface from a control object, and alone maps fw-cfg's registers.

### Life cycle
- `dmaguard` is a passive server (ADR-50), started by `init` first (before `ui`, which asks it for its screen). It never prints: its console would be `ui`, which may be waiting on it. A refusal is a record in a page `init` reads (`Reports`) and a signal on `init`'s own notification: `init` logs it and ends the driver.
- **Windows.** `init` describes each driver in a `Window` of a table `dmaguard` reads (class, data zone, control zone, BARs, configuration page) and maps them into `dmaguard`'s window for it. The control zone is contiguous and sized by class (`abi::dmaguard::control_size`: 32 KiB for virtio and NVMe, a page for ramfb, 256 KiB for xHCI: four objects a device and the scratchpad), the driver's (it goes when the driver goes); the copies mapped in `dmaguard` are the driver's too, the page tables `dmaguard`'s.
- **A driver ends.** `init` clears its window first (further requests are refused), then calls `DROP`, which returns once any request of it `dmaguard` was handling is done; only then does `init` stop bus mastering and free the driver. `dmaguard` tidies up in `DROP`: for NVMe it deletes the I/O queues through the admin queue (QEMU's reset would leave their completions uncounted, ADR-48), which the next `blk` used to do through a queue that is now gone.
- **`dmaguard` ends.** It is started again, then every driver with a window ends and starts again (their windows went with it).
- No SMMU on these VMs, so `dmaguard` is always the mechanism; `lspci` says so.

### Verification
- The checks are pure functions over byte arrays (`crates/dmacheck`), proven with Kani (ADR-45): for every input, an accepted entry has every address field inside the allowed ranges. They run in `cargo xtask check`.

### What the drivers changed
- **virtio** (`drivers/virtio-net`): its `Transport` writes through `dmaguard`; `virtio-drivers`' own transports are kept for reads only and never dropped (their `Drop` resets the device with a write of its own). `virtio-drivers` sizes BARs by writing all ones to them: the driver's `Config` answers that probe from `init`'s BAR lengths. QEMU's virtio-mmio card runs as version 2 (`force-legacy=false`): the legacy layout puts the used ring in the same area as the descriptors. `SYNC` comes with the crate's notifications and after each batch of `nic` (the crate skips notifying while the device says so).
- **`nvme`, `xhci`**: a `Guard` trait (`write`, `object`, `sync`, `control`) that `blk` and `usb` implement with `CAP_GUARD` calls; the crates stay free of the system.
- **`resource`**: cap copies counted per owner; the spawn and exit leak check missed a driver's new copies (`dmaguard`'s mappings) when it started meanwhile.

## Consequences

- A driver with a bug, or taken over, can no longer make its device write outside its own zones. A device that DMAs at will (the hypervisor's own code) is out of reach: only an IOMMU stops that; recorded in `known-limits.md`.
- One IPC per batch and per register write. Criteria: `net_tcp_mbps` ≥ 20, `fs_read_mbps` at most 15 % lower. Start-up writes many registers: `usb: ready` 82 → 232 ms on QEMU (limit 2 s).
- `dmaguard` must know each descriptor format: three classes and fw-cfg, small checkers.
- One more system process (10).
