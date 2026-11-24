# ADR-40: All of WASI Preview 1, checked by the official test suite

**Status:** Accepted.

## Context
After earlier, `run` offered 26 of WASI Preview 1's 46 calls: modules written for seOS ran, software built for `wasm32-wasip1` elsewhere mostly did not (no `rename`, no positional reads and writes, no `fsync`, no file sizes or times, no non-blocking sockets). `wasmi` ran without SIMD, and with its strict limits a module could have at most 10,000 functions: CPython has 10,654.

## Decision

### The calls
- All 46 calls are defined (`apps/wasm/src/main.rs`, `files.rs`); a call outside Preview 1 still answers `ENOSYS` and the module goes on.
- **`fs` gains what was missing:** a file's size set to any value (`TRUNCATE` with a size: cut, or grown with a hole that reads as zeros), access and modification times with nanoseconds (`SET_TIMES`, kept in ext2's large-inode extra fields, `i_atime_extra` and `i_mtime_extra`), append mode switched on an open handle (`SET_APPEND`, every write at the end, as POSIX), and the inode number and file system in every `stat`. `rename` follows POSIX: a file replaces a file, a directory an empty directory, never a non-empty one.
- **Descriptors:** stdin, stdout and stderr are entries of the module's table like the others, so they can be closed and renumbered. Each descriptor keeps its flags (`APPEND`, `NONBLOCK`, `SYNC`) and what it was opened for (reading, writing): a write through a descriptor opened for reading fails with `EBADF`. Rights are reported from that (a directory has no `fd_seek` right; stdio has no seek or tell, which is what `isatty` checks).
- **Rights are not narrowed:** `fd_fdstat_set_rights` answers `ENOTSUP`, as wasmtime does. What a descriptor may do is decided by what it was opened for and by `fs`'s permissions.
- **`..` may not leave a directory descriptor**, not only the directory given (as cap-std): a descriptor for a subdirectory is a capability for what is below it.
- **Links:** seOS had none (ADR-37): `path_symlink` and `path_link` answered `ENOTSUP`. ADR-41 adds them, followed inside a directory given only. `proc_raise` answers `ENOTSUP` (no signals).
- **Waiting:** `poll_oneoff` takes clocks and descriptors: files and stdout are always ready; stdin and sockets are waited on with `libos::poll` until the first clock. Non-blocking sockets (`fd_fdstat_set_flags`, `sock_accept` with `NONBLOCK`) answer `EAGAIN`.
- **Clocks:** the real-time clock has nanoseconds (the RTC's second plus the counter); `clock_res_get` is the counter's tick (42 ns on QEMU's 24 MHz counter).

### The interpreter
- `wasmi` with **SIMD** (and relaxed SIMD), as its standardized proposals; no new dependency (a crate feature).
- **Guaranteed tail calls** (`wasmi`'s feature `unstable`: its handlers pass control by `become`, Rust's `explicit_tail_calls`, on the nightly toolchain seOS already uses). Without `wasmi`'s default features, its handlers are dispatched by ordinary tail calls that LLVM is not obliged to make: some grow the native stack with every instruction they run. A short module never noticed; SQLite inserting 100,000 rows overflowed even a 1 MiB stack. `wasmi`'s portable (loop) dispatch also fixes it (14 KiB of stack at most), but ran 200 million instructions in 217 ms instead of 68 ms: 3.2 times slower. With `become`: 65 ms, and SQLite's 100,000 rows in 1.4 s instead of 1.7 s.
- **Limits:** `wasmi`'s strict limits (globals, tables, one memory, segments, 32 parameters and results, at least 40 bytes a function on average) are checked by `sandbox::module` before loading, because `wasmi` cannot change one of them alone; the number of functions follows the module's memory: 4,000 per MiB, at least 10,000, at most 100,000 (64,000 with the default 16 MiB). A function costs little until it first runs (`wasmi` compiles lazily).

### The proof
- The official `wasi-testsuite` (Preview 1: 72 tests, 46 in Rust, 14 in C, 12 in AssemblyScript) is vendored in `tests/wasi-testsuite` without the modules' custom sections (104 MB down to 4.4 MB), and runs on seOS over SSH in `cargo xtask test` and `cargo xtask wasi-test`, as the official runner runs wasmtime.
- **Exceptions** (`xtask/src/wasi.rs`, `EXCEPTIONS`): the 7 tests that needed symbolic or hard links (`nofollow_errors`, `path_exists`, `path_link`, `path_symlink_trailing_slashes`, `readlink`, `symlink_create`, `symlink_filestat`). The maintainer chose to fix them rather than approve them: ADR-41, and the list is empty.
- Real applications built from their released sources, unchanged (compiler options only), with Q3's tools: SQLite 3.54.1's shell, QuickJS-ng 0.18.0, ripgrep 16.0.0 (`cargo xtask wasi-test`, `test`).

## Rejected alternatives
- **Symbolic links in `fs`:** a link is a way out of a directory given (ADR-37). ADR-41 still keeps `fs` from following any; `/bin/wasm` follows them inside a directory given.
- **Rights narrowed by `fd_fdstat_set_rights`:** Preview 2 drops rights; wasmtime refuses the call. Tests that need it skip it when it answers `ENOTSUP`.
- **A larger stack for `/bin/wasm`** (`PT_GNU_STACK`, tried): it hid the dispatch's stack growth until a longer run; `become` removes it.
- **The portable dispatch** (tried): safe on any toolchain, but 3.2 times slower; the soak's endless-loop modules took three times as long.
- **SQLite's default WASI locks** (`unix-dotfile`): a module killed while writing leaves its lock directory, and its restart is refused "database is locked". Built with `unix-none`: a module owns its directory, and the journal still rolls back (upstream's WASI port weighs the same choice).

## Consequences
- Software built for `wasm32-wasip1` runs unchanged unless it needs signals, threads or processes (links since ADR-41).
- `explicit_tail_calls` is an incomplete nightly feature: a toolchain update may break it (the build fails then; it cannot silently grow the stack). The portable dispatch is the fallback: one feature in `Cargo.toml`. earlier measures computation against native code (and decides on AOT).
- SIMD made `/bin/wasm` 380 KB larger (1.3 MB), and a module's start 2.5 ms slower (8.7 to 11.9 ms in `bench`, the image read cold from the disk and copied page by page). Three changes outside `/bin/wasm` brought it to 8.0 ms: an `EXEC` buffer over 1 MiB in 2 MiB pages (`abi::EXEC_LARGE`; 2 ms of mapping), an image's frames made 256 per `untyped_retype` (`resource::alloc_copies`), and `fs`'s read-ahead (the victims chosen in one pass, not one pass per block; the window doubled up to 512 KiB). Every program starts faster for it.
- CPython 3.14 (10,654 functions) loads, but needs 40 MiB of memory at start: more than a program's quarter of QEMU's 256 MB test machine. On a 1 GB machine it fits.
