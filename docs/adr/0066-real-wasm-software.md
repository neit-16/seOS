# ADR-66: Real WebAssembly software, compared byte for byte

**Status:** Accepted.

## Context

- The specification tests (ADR-65) check instructions one at a time.
- Before earlier, real programs on seOS were three (SQLite, QuickJS, ripgrep), each checked by its own output and on one input.
- The plan asks for real, compute-heavy software in several languages. Each program is to run on both engines with the same input, its output compared byte for byte with the host's Wasmtime, and its time compared with a native build.

## Decision

**`cargo xtask workloads`** (`xtask/src/workloads.rs`) builds ten programs from their released sources, unchanged:
- compiler options only;
- plus `examples/wasm-workloads/c/wasi-shim.c` for what wasi-libc lacks (owners, temporary files), answering "not supported".

Each program is built for `wasm32-wasip1` and for the Mac.

| Program | Source | Tool |
|---|---|---|
| zstd 1.6.0 | its command line | wasi-sdk 34 |
| brotli 1.2.1 | its command line | wasi-sdk 34 |
| xz 5.8.5 | liblzma with a 60-line driver (`c/xzpipe.c`); xz's command line needs signals, alarms and owners | wasi-sdk 34 |
| Lua 5.4.8 | `setjmp`/`longjmp` through WebAssembly exceptions | wasi-sdk 34 |
| CPython 3.15.2 | the official WASI build, as released | none |
| `image` 0.25 | resize, blur, sharpen, PNG; built with SIMD | Rust |
| tract 0.21 | MNIST's ONNX model, 300 inferences | Rust |
| RustCrypto | SHA-2, SHA-3, BLAKE2, AES-GCM, ChaCha20-Poly1305, Ed25519 | Rust |
| nlohmann/json 3.12.0 | with C++ exceptions | wasi-sdk 34 |
| Go's standard library | regexp, sort, SHA-256, JSON, gzip | TinyGo |

The drivers of the Rust, C++, Go and script programs are ours, in `examples/wasm-workloads`.

**The reference is Wasmtime 51's command line on the Mac**, the same engine and version as `/bin/aot`. It runs each `.wasm` on a fixed input (2 MiB of text, a 1024x1024 picture, the model), and its output and every file it writes become the reference.

**On seOS** (QEMU with 1 GiB of RAM, `init` built for release), each program runs on both engines through `run`, with its directories and memory, and with `--fuel 0`. `cmp` compares every output with the reference. `time` gives the time.

**The native builds** of the same sources are timed. Each must print and write the same bytes as on WebAssembly, except in three cases:
- CPython: the Mac's Python is another build;
- `image` and tract: their floating-point results go through the Mac's libm and NEON's order of sums.

**A program an engine cannot take is refused when it loads, saying why**, and the test checks the message:
- `wasmi` has no exceptions (Lua, C++);
- the limits on modules that seOS keeps from `wasmi`'s strict ones refuse brotli (5,076 data segments, the limit is 1,000) and TinyGo's output (functions with 51 parameters, the limit is 32).

**The tools** are pinned by SHA-256 and downloaded into `target/workloads`:
- wasi-sdk 34, for C++ exceptions and `setjmp`/`longjmp`, which Homebrew's libc++ lacks;
- Wasmtime 51's command line;
- the sources and CPython's build.

`--release` builds `init` for this command. A test build's unoptimized `init` checks an `.aot` file's signature ten times slower (4.7 s for tract's 54 MB instead of 0.47 s), which is not what a release does.

## Rejected alternatives

| Alternative | Why not |
|---|---|
| Comparing with the native build only | Floating point and CPython's version differ legitimately; Wasmtime on the Mac runs the very same bytes |
| xz's own command line with more stubs | `sigaction`, `alarm` and `geteuid` stubs would change what the program does; the library is the compressor |
| Pure-Rust compressors (`ruzstd`, `brotli` crate, `lzma-rs`) | Not the reference implementations people use |
| Raising the module limits so that brotli and TinyGo run on `wasmi` | A change to what untrusted modules may hold, the maintainer's to decide; `/bin/aot` runs them |

## Consequences

- **Every program that loads gives the reference's bytes on both engines.** That is 10 programs on Wasmtime and 6 on `wasmi`; the other 4 are refused at load, saying why.
- `/bin/aot` is 1.5 to 4.6 times slower than the Mac's Wasmtime, startup included. `wasmi` is 1.3 to 8.4 times slower than `/bin/aot` (table earlier report).
- CPython runs, given 96 MiB with `--memory` on a 1 GiB machine. On QEMU's 256 MiB test machine a program's share (ADR-39) is too small for it.
- The downloads take about 300 MB in `target/workloads`; the first build takes about 10 minutes.
