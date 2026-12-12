# ADR-62: The A/B disk: a boot chooser, two system slots, a data partition

**Status:** Accepted.

## Context

- **Remote updates must not touch the running system.** The new one is written beside it, and the machine must be able to go back.
- **Today one ext3 partition holds everything:** programs and the machine's own data (`/etc`, `/home`).
- **The firmware (VirtualBox, edk2) runs one file, `\EFI\BOOT\BOOTAA64.EFI`,** and seOS cannot write FAT.
- **`init` pins the digests of `/bin/login`, `/sbin/net` and `/sbin/svcmgr`** (ADR-22), so a boot image and its programs belong together.

## Decision

**The disk** (GPT, 1 MiB aligned):

| Partition | Size | Holds |
|---|---|---|
| ESP (FAT32) | 64 MiB | `boot/chooser` as `\EFI\BOOT\BOOTAA64.EFI`: never updated |
| `seos-state` | 1 MiB | The slots' state |
| `seos-boot-a`, `-b` (raw) | 8 MiB each | The elfloader's EFI image (kernel, `init` and the servers it embeds) |
| `seos-data` (ext3, journaled) | the rest | `/`: `/etc`, `/home`, `/root`, `/var`, `/usr/local`, … |
| `seos-sys-a`, `-b` (ext2) | 48 MiB each | `/bin`, `/sbin`, `/usr` (but `/usr/local`) |

Each has its own partition type (`abi::disk`), so the order on the disk is free. The system slots come last, after the data partition.

**`boot/chooser`:**
- a UEFI application of about 230 lines, with no dependency (`aarch64-unknown-uefi`, 3.5 KB);
- it finds boot slot A on a disk through BlockIO, reads it whole into memory, and starts it (`LoadImage` from the buffer, `StartImage`);
- it never writes the ESP;
- shown in the earlier spike on QEMU (edk2) and VirtualBox 7.2.22.

**`fs` mounts:**
- the data partition at `/`, as before, with the journal;
- system slot A for paths under `/bin`, `/sbin` and `/usr`, but `/usr/local`.

The slot is **read-only at run time**:
- it is wrapped in `vfs::ReadOnly`, so every change is `NotPermitted` before it reaches the disk;
- it has no journal, and mounting it writes nothing;
- only an update writes a slot: whole, raw, and while it is not mounted.

**One block cache for the disk:**
- shared (`Rc<RefCell>`) by both file systems through views, each with its own offset and length;
- its numbering starts at the data partition, so the journal's block numbers are unchanged.

**`/usr/local` is the machine's own:**
- its programs go in `/usr/local/bin`, which is first in the default `PATH` (`abi::PATH`, `/usr/local/bin:/bin`);
- test disks also carry the test suites there (`/usr/local/share/wasm-tests`) and the escape tests' box: the tests write in them.

**A disk with one Linux partition** (made) still mounts as before.

## Rejected alternatives

| Alternative | Why not |
|---|---|
| Both slots and the data on ext3, through two caches | The cache owns the requests to `blk` and holds the journal: two of them would share the disk region and the request page |
| Copying `/etc` and `/home` into the new slot at each update | A slot then holds data: changes made after the copy are lost, and a rollback loses everything since the update |
| The chooser writing a state file on the ESP | seOS cannot write FAT; a raw state partition needs no file system on either side |
| `/bin` writable, changes lost at the next update | Silent loss; a read-only `/bin` says at once where programs belong (`/usr/local/bin`) |

## Consequences

- **Test disks are 448 MiB** (was 320); release disks stay 256 MiB, with about 80 MiB of data.
- **`cp x /bin/` now fails:** programs installed on a machine go to `/usr/local/bin`. The test suite's own step does so.
- **`e2fsck` on the host checks system slot A** after each test, besides the data partition.
- **`fs` must keep the slot's blocks clean:** `View` ignores a dirty mark on a read-only view, and `ReadOnly` refuses every change first.
- **Open:** a test build started through the chooser on VirtualBox hung once in `init`'s RTC self-test. It has not been reproduced in 6 boots since; the suites boot that way on every run from now on.
