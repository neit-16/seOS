# ADR-21: Files on ext2, a two-partition disk, and `fs` as one process

**Status:** Accepted.

## Context
This makes files persistent. Both targets have an NVMe disk on PCIe (VirtualBox ARM and QEMU `-device nvme`). The plan proposed FAT32 through the `fatfs` crate on a single partition that is both the EFI system partition and `/`, and asked the maintainer whether to invest in ext2 instead.

## Decision
- **ext2, our own code** (`crates/ext2`, about 800 lines with comments): revision 1, 4 KiB blocks, no htree directories, no journal, no extended attributes. It keeps owner and mode bits on disk, which permissions need; FAT32 would have needed a separate permission store. Host-tested against images made by `mke2fs` and checked with `e2fsck` and `debugfs`.
- **Two GPT partitions** (`cargo xtask image`, `cargo xtask disk`): an EFI system partition (FAT32, 64 MiB, `\EFI\BOOT\BOOTAA64.EFI`, made by mtools) used only for booting, and the system partition (ext2, the rest; GPT type "Linux file system data", made by `mke2fs -d` from a small tree: `/etc/fs`, `/home`, `/tmp`). `fs` mounts the first Linux partition it finds at `/`. Disk size: `--disk-mib`, 160 MiB by default.
- **One process `fs`** (ADR-3): the NVMe driver (`drivers/nvme`, a crate), the block cache, ext2, a RAM file system at `/tmp` and a small VFS trait (`servers/fs/src/vfs.rs`) between them, so another file system can be added. The driver is a function call away, no IPC inside `fs`.
- **Hardware access through `init`**: `devices` scans PCIe bus 0 from the DTB's ECAM (`lspci`) and assigns BARs the firmware left unset. A driver asks `init` for its BAR mapping (`MAP_PCI`), its INTx interrupt (`PCI_IRQ`, one holder per line; no MSI, VirtualBox ARM has no GIC ITS) and contiguous memory for DMA (`DMA_ALLOC`, one 2 MiB page with its physical address).
- **The block cache lives in the DMA region**, so the disk reads straight into it (one PRP entry per cache page, up to 64 KiB per command). 2 MiB by default (`cache_kib=` in `/etc/fs`), least recently used blocks replaced, read-ahead of up to 128 KiB on sequential misses. Changes are written back in one batch on `sync`, when a modified block must be replaced, or a second after the first change. The second comes from `devices::ALARM`, which signals `fs`'s notification: `fs` never blocks on a timer. `shutdown`, `reboot` and the power button (through `init`, which starts `poweroff`) sync first.
- **File handles are numbers in a per-client table**, not caps: the badge says who is calling (ADR-6), so a client can only use its own handles, and programs need no cap slots or CNode management. `init` tells `fs` when a process ends (a bit in the page they share, plus a signal), so a reused process index never inherits handles.
- **`fs` restarts after a crash** (at most 5 times): `init` gives the running programs a new handle and shares their session frames again. The one request in flight would wait forever (without MCS the reply cap dies with the server), so `fs` publishes the client it is serving and `init` makes that call return `Closed` (it rewrites the client's `pc` past the `svc` and puts the status in `x1`). Requests still queued are re-sent by the kernel to the new `fs`. *ADR-47: with MCS, `init` ends that request with `Closed` through `fs`'s reply object.*

## Rejected alternatives
- **FAT32 with `fatfs`**: less code to write and readable by any host, but no owners or permissions on disk (permissions would need a side table), a dependency, and short names / case folding to manage.
- **One partition for EFI and `/`**: simpler image, but the boot files would sit in the user's `/`, and the system partition could not be ext2 (UEFI reads only FAT).
- **Opening files by cap transfer**: the ADR-9 ideal, but every program would manage free cap slots and delete caps on close, and `fs` could not revoke them when a client dies; the badge already identifies the client.
- **Waiting for a timer in `fs`** (a blocking `sleep`): a server must not block; and the kernel has one shared timer, owned by `devices` (patch 5;, `devices`' timer thread, ADR-47).

## Consequences
- macOS cannot mount ext2. The host reads the disk with e2fsprogs (`debugfs`, `e2fsck`), now a required tool (`brew install e2fsprogs`, keg-only: xtask finds it in its Homebrew directory). The tests check every run's disk this way.
- No journal: a power cut loses up to a second of changes, and a cut during a write-back could leave the disk inconsistent. A cut between batches leaves it consistent (checked: a QEMU run killed without sync passes `e2fsck`).
- DMA without an IOMMU: see `docs/security/known-limits.md`.
- Each program gets one more 64 KiB session (`spawn` + `exit` 197 → 234 µs); `ui`'s session went from 64 to 16 KiB to compensate in RAM.

## Effect on simplicity, resources and speed
About 2,700 lines (ext2 with tests 950, `fs` 1,100, NVMe 280, PCI 110, `libos::fs` 190, shell commands 210), no new dependency. `fs` uses 2.3 MiB (2 MiB of it the DMA region and cache; budget 4 MB). `ls -l` of 1,000 files 178 µs (budget 100 ms), open + read 4 KB cached 6 µs (budget 50 µs), NVMe reads 1.3 GB/s (budget 50 MB/s).
