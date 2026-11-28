# ADR-52: an ext3 journal for the system partition

**Status:** Accepted.

## Context

- **ADR-21:** the system partition is ext2 without a journal. `fs` writes back its cache within a second of the first change. A power cut during a write-back can leave the metadata half written: a block bitmap that does not match the inodes, a directory entry pointing at an inode not yet written. `e2fsck` then finds errors.
- after a power cut in the middle of writes, `e2fsck` is clean and a file `fsync`ed before reads back whole.
- **Decision:** an ext3-style journal (JBD2, metadata, ordered data), not ordered writes alone. Without a journal, ordered writes cannot keep every count consistent at every crash point.

## Decision

### Format
- **What `mke2fs -t ext3 -J size=4` makes:** `has_journal`, the journal in inode 8, 1,024 blocks of 4 KiB. It is JBD2 version 2, with no journal features (no checksums, no 64-bit block numbers): 8-byte tags.
- `e2fsck` and Linux replay what seOS writes; seOS replays what they write, including a journal Linux left wrapped with several transactions.
- The rest of the file system stays what the `ext2` crate already handles. It refuses unknown incompatible features, except `needs_recovery`.

### One transaction at a time
- A flush (`fs`'s write-back: a second after the first change, `sync`, a dirty block evicted) is one transaction. Every dirty metadata block goes into it: the superblock, group descriptors, bitmaps, inode tables, directories, indirect blocks, symlink targets.
- File contents are marked data (`Blocks::dirty_data`; the last marking of a block wins). They are never journaled.
- **Order, each step after the last is done:**
  1. File data, at home.
  2. The journal superblock pointing at the transaction, its descriptor, and the metadata copies, at the journal's start.
  3. The commit block.
  4. The metadata, at home.
  5. The journal superblock, empty.
- **A crash before step 3 completes** replays nothing: the metadata is as it was, and new data blocks are unreferenced or overwrite a file's own blocks.
- **A crash after step 3** replays the copies at the next mount.
- **Every transaction is checkpointed before the next.** The journal holds at most one transaction, so a replay never writes an old copy over a block's newer contents.
- **A freed block is held until its transaction commits** (`Ext2::committed`). File data goes home before the commit, so a block freed and given to a file at once could take the file's data while the last committed metadata still has it as a directory's. The power cut test found exactly that: "directory corrupted". JBD2 keeps the same rule. On a disk full but for held blocks, `fs` commits and tries once more.
- **A transaction commits only between requests.** When the cache has to make room it writes file data (always safe) and replaces modified metadata last. `fs` commits once metadata fills a quarter of the cache. The first power cut test found a commit in the middle of a request, without the file system's counts: a block bitmap and free counts that did not match.
- **Size:** a transaction is at most the cache (2,024 KiB, 506 blocks), so it always fits the 4 MiB journal. If one did not fit, the flush would write without the journal.
- **Escape:** a copy whose first word is the journal's magic number is written with it zeroed, and its tag says so (JBD2's escape).

### Replay
- `Ext2::mount` reads the journal superblock. If it is not empty, `mount` reads the committed transactions and copies their blocks into the cache as data.
- `fs`'s next flush writes those blocks home first. The journal keeps the transaction until then, so a crash meanwhile replays it again.
- `mount` reloads the superblock and group descriptors, which may be among the blocks replayed.
- `needs_recovery` is set at mount, as Linux does while mounted. `e2fsck -fn` accepts it with an empty journal.

### Where it lives
- `crates/ext2/src/journal.rs`: the format, a transaction's plan, the reading of committed transactions. It is pure and tested on the host.
- `fs`'s cache: the writes, from its slots and from four staging pages at the end of the disk region (descriptor, the journal superblock, commit). An escaped copy is written from its slot with the first word zeroed, and restored before the block goes home.

### fsync
- `File::sync_all`, `libos::fs::sync`, WASI's `fd_sync` and `fd_datasync`, and a Preview 2 `sync`: all flush everything, one transaction.
- Finer grain (one file's blocks only) would save writes but not change what survives.

### Checks
- **Host test** (`crates/ext2`): a flush that also frees a directory's blocks and writes new files is crashed in every step, with several subsets of each step's writes (a disk finishes a step's writes in any order). After seOS's replay, and after `e2fsck`'s own (`-E journal_only`, nothing else repaired), `e2fsck -fn` is clean and a file of the flush before reads back whole.
  - Without the journal, `e2fsck` catches 5 of 5 such partial writes.
- **`host_check`** (the suites): the host replays the journal (`-E journal_only`), then `e2fsck -fn` must be clean. `-fy` exit code 1 would hide repairs.
- **`power-cut-writes`:** three power cuts in the middle of `fsload`'s churn on the same disk, each at a different moment. After each, the host check is clean and a file `sync`ed before is whole. Each next boot replays what the last cut left.

## Consequences

- **More writes per flush:**
  - Each metadata block is written twice (journal, then home).
  - Each flush writes three blocks more: commit, and the journal superblock twice.
  - Each step waits for the one before.
  - Measured: 8 MiB written and synced 7 % slower than on ext2; 1,000 files created and synced, no slower.
- **The disk must be ext3:** the image is made so. An ext2 partition still mounts and works as before, without crash safety.
- **No disk write cache flush command** between steps. QEMU's NVMe has finished a write when it completes it, and so has VirtualBox's (the host file). A disk with a volatile cache would need NVMe Flush between steps; noted in `known-limits.md`.
- **The cache is four pages smaller** (the staging pages).
