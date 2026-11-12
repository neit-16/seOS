# The `fs` protocol

`fs` serves files over the handle protocol (`docs/ipc/handle.md`, ADR-9). Every program has `CAP_FS` (badge = its process index) and a 64 KiB session region shared with `fs` at `SHM_FS`. Constants are in `abi::fs`; programs use `libos::fs` rather than this protocol directly.

## Handles

`open` returns a handle number in a table `fs` keeps per client. The client is identified by the badge (ADR-6), never by the message, so a client can only use its own handles. `fs` closes a client's handles when `init` reports it ended (`FsPage::ended`). At most 256 handles are open, all clients together.

Handles carry a position: `read` and `write` start there and move it. Directories are opened like files and read as records.

## Requests

Request words: label (operation), word 1, `offset`, `len`. Paths are UTF-8 bytes at (`offset`, `len`) of the session region. They are taken from `/` and normalized (`.`, `..`, repeated `/`); programs with a current directory make them absolute first.

| Operation | Word 1 | `offset`, `len` | Reply value |
|---|---|---|---|
| `open` | flags: `WRITE` 1, `CREATE` 2, `TRUNCATE` 4, `APPEND` 8, `EXCLUSIVE` 16 | path | the handle |
| `read` | handle | where in the region, how much | bytes read (0 at the end) |
| `write` | handle | where in the region, how much | bytes written |
| `stat` | handle | where to put a `FileStat` | 0 |
| `close` | handle | — | 0 |
| `control` `SEEK` 1 | | `offset` = new position, `len` = handle | the position |
| `control` `TRUNCATE` 2 | | `len` = handle (opened for writing) | 0; the file becomes empty |
| `control` `SYNC` 3 | | — | 0 once everything cached is on the disk |
| `control` `MKDIR` 4, `RMDIR` 5, `UNLINK` 6 | | path | 0 |
| `control` `RENAME` 7 | | `"old\0new"` | 0; replaces a file of the new name; not between `/` and `/tmp` (`NotPermitted`) |
| `control` `STATFS` 8 | | — | 0; an `FsStat` (total and free bytes of `/`) at region offset 0 |
| `control` `STAT_PATH` 9 | | path | 0; a `FileStat` at region offset 0 |
| `control` `PIPE` 10 | | — | 0; the read and write handles of a new pipe, two u64 at region offset 0 |
| `control` `SHARE` 11 | | `len` = handle | a single-use token for another process |
| `control` `REDEEM` 12 | | `offset` = token | the caller's own handle to the shared file or pipe end |
| `control` `DROP_TOKEN` 13 | | `offset` = token | 0; forgets a token nobody will redeem |

`FileStat`: `size: u64`, `mtime: u64` (seconds since the Unix epoch), `kind: u8` (1 file, 2 directory).

Directory records (`read` on a directory): `size: u64`, `mtime: u32`, `kind: u8`, name length `u8`, 2 bytes of padding, the name; each record padded to 8 bytes. As many whole records as fit; `.` and `..` included. `ls -l` of 1,000 files is one or two requests.

Errors: `NotFound`, `Exists`, `NotDir`, `IsDir`, `NotEmpty`, `NoSpace`, `TooLarge` (name over 255 bytes, region overrun), `BadHandle`, `NotPermitted` (write on a read-only handle), `BadRequest` (bad UTF-8, disk error, moving a directory into itself).

## Pipes and shared handles

A pipe has a 16 KiB buffer. `read` on an empty pipe and `write` on a full one wait (the reply is deferred) until the other end moves data; `read` returns 0 once every write end is closed, `write` returns `Closed` once every read end is closed. One request may wait per end.

`SHARE` and `REDEEM` pass a handle to another process: the parent shares, puts the token in the child's settings (`stdout=fs:<token>`, ADR-22), and the child's `libos` redeems it before `main`. The token keeps a pipe end open until it is redeemed, dropped, or its issuer ends; the redeemed handle has its own position.

## Mounts

- `/`: ext2 on the disk's first GPT partition of type "Linux file system data" (ADR-21).
- `/tmp`: files in RAM, at most 512 KiB, gone at power off.

If the disk has no such partition, only `/tmp` works.

## Caching and durability

Disk blocks are cached in a fixed region (2 MiB by default, `cache_kib=` in `/etc/fs`), least recently used blocks replaced. Sequential reads read ahead up to 128 KiB. Changes are written back on `SYNC`, when a modified block must be replaced, or a second after the first change (`devices::ALARM` signals `fs`). `shutdown`, `reboot` and the power button sync first. There is no journal: a power cut can lose the last second of changes; `fs` writes everything back in one batch, so the disk stays consistent between batches.

## Speed (Apple M1, QEMU + HVF, release, median of 20)

| Measurement | Value | Budget |
|---|---|---|
| `ls -l` of a directory of 1,000 files | 178 µs | 100 ms |
| `open` + `read` 4 KB (cached) + `close` | 6.0 µs | 50 µs |
| Sequential read of an 8 MiB file through `fs` (mostly from the disk) | 650 MB/s | — |
| NVMe sequential read, 64 KiB commands (`fs` self-test) | 1,278 MB/s | 50 MB/s |
