# ADR-36: WebAssembly modules with `wasmi` and a minimal WASI

**Status:** Accepted.

## Context
The edge direction runs applications as WebAssembly modules: portable, sandboxed by their format, small. `run hello.wasm` prints "hello" in an SSH session. Constraints:
- `no_std` user space, dependency budget 32 (19 used), licences that fit AGPL-3.0 plus a commercial licence.
- A broken or hostile module must end only its own command.
- A small module starts within 20 ms.

## Decision

### `/bin/wasm`, one process per module
- `apps/wasm`: the `wasmi` interpreter (2.0, `no_std`, features `validate` and `libm`; earlier adds `simd` and `unstable`, ADR-40) in one program. `run` is a `#!/bin/wasm` stub, so `run app.wasm [args]` and `wasm app.wasm [args]` are the same.
- Every `run` is a process of its own: seL4 isolates it, and its memory goes back when it ends.
- The module is read whole into memory (from the disk or `/tmp`), then validated, compiled and started (`_start`).
- Exit codes:
  - the module's own code (`proc_exit`), or 0 when `_start` returns;
  - 134 when it traps, with the trap on stderr;
  - 1 when it is not a valid module; 2 for a usage error.

### WASI Preview 1, the core
- Offered: `fd_write` (fd 1 and 2: the console, a pipe, a file, or the SSH session's pty), `args_get`, `args_sizes_get`, `environ_get`, `environ_sizes_get`, `clock_time_get`, `random_get`, `proc_exit`.
  - Clock 0 is the RTC's time, to the second. Clocks 1–3 read the monotonic counter, in nanoseconds.
  - `random_get` reads `devices`' generator.
- `fd_prestat_get` answers `EBADF`: no directory is given to modules yet. wasi-libc, which Rust's standard library uses, looks for preopened directories at start, and exits with `EX_OSERR` (71) on any answer but `EBADF`.
- Every other WASI function a module imports is defined as answering `ENOSYS`, so the module still links and runs. If its type returns no errno, calling it traps instead.

### Untrusted modules
- wasmi's `EnforcedLimits::strict()`: at most 10,000 functions, 1,000 globals, 100 tables, 1 memory, 1,000 element and data segments; a floor on average function size against compile-time floods. *ADR-40: the same limits, checked by `sandbox::module`, but the functions follow the module's memory (up to 100,000).*
- **Counts checked before wasmi** (`check_counts`): a list section whose entry count is more than its bytes is refused.
  - wasmparser reserves room for the count it reads before reading the entries.
  - Found by `cargo xtask fuzz wasm`: an 86-byte import section that claimed 638,280 imports asked for 44 MB, and the allocation failure ended the process.
  - Each entry takes at least one byte, so the check bounds what wasmparser reserves by the module's size. It is kept as a test (`tests/wasm/bad/import-count.wasm`).
- A module's linear memory may grow to 16 MiB (`StoreLimits`). Time and fuel limits come.

### Test modules and tools
- `tests/wasm`: modules in Rust for `wasm32-wasip1` (a workspace of its own, `rust-toolchain.toml` names the target). `hello` (arguments, exit code 3), `trap` (`unreachable`), `probe` (the calls offered, one that is not).
- xtask builds them into the disk's `/usr/share/wasm`.
- `wasm --fuzz <secs> <seed>` (`cargo xtask fuzz wasm`): broken copies of `hello.wasm` (bytes flipped, overwritten, cut, inserted, or random after a good header) to the loader. A new engine each time, because a wasmi engine keeps every module's compiled code until it is dropped.
- `bench`: `wasm_start_us`, `time run hello.wasm` from Enter to the prompt.

## Rejected alternatives
- **A JIT** (`wasmtime`, `wasmer`): `std`, much larger, and writable-executable memory, which `init` refuses (W^X).
- **One long-lived `wasm` server running many modules:** a hostile module could then disturb the others, and memory would not go back on exit.
- **Our own WASI layer outside the interpreter process:** more IPC for every call, no gain while modules see only stdout, the clock and random bytes.

## Consequences
- `/bin/wasm` is 860 KB (wasmi and wasmparser); `/bin` stays within its 4 MiB budget.
- One more dependency in the workspace (`wasmi`; 20 of 32). It pulls seven crates, all MIT or Apache-2.0.
- Modules get no files, sockets or directories yet. Their wall clock has one-second resolution.
- An interpreter is slower than native code; earlier measures start time only.
