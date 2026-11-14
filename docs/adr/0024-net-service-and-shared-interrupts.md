# ADR-24: The `net` service, shared PCI interrupts, init's slot use

**Status:** Accepted.

## Context
This adds networking: a virtio-net driver and TCP/IP in one process (`net`, ADR-3), using the `virtio-drivers` and `smoltcp` crates (the plan). Three facts shaped the design:

- On VirtualBox ARM the network card and the NVMe disk share one PCIe INTx line (SPI 35); until now a line could have one driver.
- `init`'s boot image budget is 512 KB and it already embeds `ui`, `devices` and `fs`; `net` is 120 KB.
- With one more server and more memory in use, `init` ran out of CSlots (its CNode is fixed at 2^14): every 4 KiB frame takes a slot, an 8 MiB Argon2 heap took 2,048, and the allocator never merged split untyped pieces (the process self-tests left 7,000 slots in fragments).

## Decision
- **`net` is a system service started from the disk**, like `login`: `/sbin/net` (mode 700), checked by its SHA-256 built into `init` (`NET_IMAGE`). `fs` sends it after mounting, and again when `init` asks (`FsPage::want_net` and a signal: `init` never calls a server). The service manager restarts it like the others.
- **A shared INTx line goes through `init`, which acknowledges it once every driver is done.** The first driver of a line gets its interrupts directly, as before. When a second driver asks (`PCI_IRQ`), `init` points the line at its own notification (badge `NOTIFY_PCI_LINE0 << line`) and signals every driver of the line. Each driver's `CAP_IRQ` becomes a send cap to `init`'s notification (badge `NOTIFY_PCI_ACK0 << (8 × line + k)`): drivers keep calling "acknowledge", which on a notification cap is a signal, so their code does not change. When all of them are done, `init` acknowledges the line. The line is level-triggered: while a device still asserts it, it fires again, so no interrupt is lost; a driver may get a spurious wake-up.
- **Rules for drivers on a shared line:** they have the same priority (`net` = `fs` = 185), so a driver that must start or catch up is never starved by its peer; and once a driver has its line, it never waits for a process that may itself be waiting for that line (`net` reads `/etc/network` from `fs` before taking its line, and takes the line before its card can interrupt).
- **Drivers see their function's configuration page** (`MAP_PCI` "BAR 6"), because virtio finds its registers through PCI capabilities. Drivers are trusted anyway (DMA, no IOMMU).
- **virtio's 64-bit queue registers are written as two 32-bit halves** (allowed by the spec): VirtualBox stops the VM ("guru meditation") on a 64-bit access to the common configuration. `drivers/virtio-net` wraps `virtio-drivers`' PCI transport for that.
- **Socket buffers are fixed:** 52 TCP buffers (16 KiB each way) inside the 2 MiB DMA region, after the virtqueues and bounce buffers; 64 sockets in all. `net` uses 2.6 MB (budget 4 MB).
- **The stack's timer is one `devices::ALARM` at smoltcp's next deadline**; nothing runs while the network is idle.
- **Programs get an 8 KiB session with `net`** (not 64 KiB like `fs`): a process must cost at most 256 KiB. It costs 248 KiB now.
- **`init` keeps its CSlots:**
  - The allocator merges free buddy halves back (a revoke of their parent) once fewer than a quarter of the slots are free; above that, split pieces are kept for reuse, which keeps `spawn` fast.
  - Heap growth (`GROW`) uses 2 MiB pages for whole 2 MiB pieces of a request, starting large requests at a 2 MiB boundary. An 8 MiB heap now takes 4 slots.

## Rejected alternatives
- **Embedding `net` in `init`:** `init` would exceed 512 KB.
- **MSI/MSI-X instead of INTx:** needs a GICv3 ITS, which the VirtualBox ARM machine does not offer; a much larger change.
- **Moving the network card to another PCI slot on VirtualBox:** not configurable for users of the OVA, and it hides a real case.
- **A larger CNode for `init`:** its bookkeeping (32 bytes per slot) would push `init`'s RAM over 2 MiB; a two-level CSpace is the long-term answer if slots run short again.
- **Socket buffers from the heap:** memory would grow with the number of sockets and could fail mid-request.

## Consequences
- An interrupt on a shared line costs two more signals (to and from `init`). The disk was measured at 1.3-1.4 GB/s with the line shared.
- Found the hard way, each a hang in testing: a driver acknowledging the line itself while the other device still asserted it made the line fire at once, waking the higher-priority driver again and again (livelock); a driver that died with its device asserting the line left only its peer to acknowledge it, starving the replacement; a driver blocked in a call to `fs` could not acknowledge the disk's interrupt `fs` was waiting for (deadlock). The three rules above answer them.
- A program sees `Closed` on its sockets after `net` restarts.
- At most 52 TCP sockets (listening ones included) and 32 waiting calls at once.

## Effect on simplicity, resources and speed
One new process (2.6 MB). New dependencies: `virtio-drivers`, `smoltcp` and `zerocopy` (already a dependency of `virtio-drivers`, named for its trait bounds). TCP download 66 MB/s on QEMU + HVF (budget 20 MB/s), ping to the NAT gateway 37 µs (budget 1 ms).
