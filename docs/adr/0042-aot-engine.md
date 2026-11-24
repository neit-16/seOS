# ADR-42: A second engine, Wasmtime ahead of time, for signed modules only

**Status:** Accepted.

## Context

Under `wasmi` (ADR-36), modules run 9.6 times slower than native code. The earlier spike ran Wasmtime 51 without std on seOS, with modules compiled ahead of time on the host: 1.27 times slower than native code, 1.52 times with fuel. The crash suite exits as it does under `/bin/wasm`.

Three properties must survive the second engine:
- **W^X.** No page is ever both writable and executable. Today no program can make memory executable at all; only `init` maps code, from ELF images.
- **Trust in code.** A compiled module is machine code. Running one that nobody vouches for would turn a Wasm sandbox escape into "run anything". Wasmtime's `cranelift` feature needs std, so seOS cannot compile modules itself.
- **One behaviour.** A module must see the same WASI, the same rights and the same limits on either engine.

## Decision

### Two programs, one WASI

- `apps/wasm` builds two programs:
  - `/bin/wasm`, with `wasmi` (unchanged, the default);
  - `/bin/aot`, with Wasmtime (`runtime` feature only, no std).
- **The WASI code is one source**, compiled once against each engine. Each program has a small `engine` module that names its engine's `Linker`, `Caller`, `Memory` and error types; `wasmi`'s API mirrors Wasmtime's.
  - Rights (`sandbox`, ADR-37), files, sockets (ADR-38) and limits behave the same on both engines by construction.
  - Fuzzing both engines checks the engines, not two copies of WASI.

### The `.aot` file: compiled on the host, signed

- `cargo xtask aot app.wasm` compiles with Wasmtime and Cranelift, using seOS's exact engine settings, and signs with Ed25519. The result is `app.aot`.
  - `xtask` and `/bin/aot` share one `Cargo.lock`, so they always use the same Wasmtime. Wasmtime also refuses a file from another version or other settings.
  - The settings: target `aarch64-sel4`, no signal-based traps (bounds checked by instructions), no virtual memory, no copy-on-write images.
- **The format** (`crates/aotfile`), one 4 KiB header page:
  - the magic `seOSaot1`, the signer's public key, the signature, the SHA-256 of the `.wasm` it came from, and the length;
  - then the compiled module (Wasmtime's `.cwasm`), page-aligned.
- **What is signed:** the magic, the `.wasm`'s hash, the length, and the SHA-256 of the compiled module. Verifying needs no copy of the module. The rest of the header page must be zero.
- **Trusted keys:** `/etc/aot-keys`, owned by root, one public key per line. `fs` hands it to `init` at boot, as it hands `/etc/services` (`init::AOT_KEYS`).
  - Test disks carry a development key that `xtask` makes (`target/aot-dev.key`, never in the repository).
  - A release disk carries only the keys its builder lists.

### `init` checks the signature before anything is executable

- A program gets fresh read-write pages at `abi::CODE` (`init::CODE`, one region per program), copies an `.aot` file in, and calls `init::CODE_SEAL`. `init` then:
  1. reads the pages through its own mapping, and checks the header, the length, that the trailing bytes are zero, that the key is trusted, and the signature over the hash of the compiled bytes;
  2. maps the same frames at the same address read-only and executable, with the instruction cache made coherent, as it maps an ELF image's code.
- A bad file leaves the pages read-write and never executable. A sealed region is never writable again. It goes when the program ends or asks `init` to free it.
- `/bin/aot` hands Wasmtime the sealed bytes in place (`Module::deserialize_raw`), with a `CustomCodeMemory` that has nothing left to do.
- So **no byte is ever executable in seOS unless it is a program image or carries a trusted signature**, whatever a module or `/bin/aot` itself does.

### Stack, limits, exit codes

- Wasm frames run on the native stack, and a program's stack is 64 KiB. `/bin/aot` runs modules on a 2 MiB stack at `abi::SCRATCH` (`libos::Scratch`).
  - Nothing is mapped below it, so an overflow faults instead of writing over the heap.
  - Wasmtime also checks its own stack limit in every function, so a module's endless recursion traps ("call stack exhausted").
- **Memory:** `StoreLimits`, from the same `--memory` and `memory_mib` as `/bin/wasm`.
- **CPU:** fuel, in bursts with `sched_yield` between them, as `/bin/wasm` does. Epoch interruption is not used for now (it needs a timer thread).
- **Exit codes:** a trap ends with 134, the CPU limit with 152, as under `/bin/wasm`. `nice` as `/bin/wasm`.
- **Module limits:** `/bin/wasm` refuses modules beyond `wasmi`'s strict limits before loading them (`sandbox::module`, ADR-40: one memory, the number of functions by memory, and others). Those bound the interpreter. `/bin/aot` has Wasmtime's own limits instead, so it may run a module `/bin/wasm` refuses (two memories, for one). The engines' fuzzing compares only modules both accept.

### Choosing the engine

- `run --engine aot app.wasm`, or `engine = "aot"` in `app.toml`. `/bin/wasm` reads the manifest, as now, and hands over to `/bin/aot`, which loads `app.aot` from beside `app.wasm`.
  - The `.aot` file must come from that `.wasm`: its SHA-256 is in the signed header.
  - A missing, unsigned or foreign `.aot` is an error that says so. It never falls back to `wasmi`, which would hide it.
- `run app.aot` also works; the rights still come from `app.toml` and the command line.
- `/bin/wasm` **execs** `/bin/aot` (`SpawnHeader::exec`; earlier started it as a child tied to `/bin/wasm`, which waited with about 1.3 MB of memory). `/bin/aot` takes `/bin/wasm`'s PID, parent, terminal, user and daemon mark, and the console if `/bin/wasm` had it (`run ... &` leaves it to the shell); `/bin/wasm` ends without an exit code. So the shell's wait, `kill <pid>` and `svcd` see the module's process, named `aot`.

## Consequences

- Wasmtime joins the dependency budget: one entry, 37 crates in its tree, 9 of them build-time only. Its license is Apache-2.0 WITH LLVM-exception (`docs/licenses.md`).
- `init` gains Ed25519 verification (`ed25519-dalek`, already a dependency).
- Updating Wasmtime means recompiling and re-signing every `.aot` file. Old ones are refused with a clear message.
- A user who is not trusted to sign can still run any `.wasm` on `wasmi`.
- Cranelift is trusted at build time. A Cranelift bug would give bad code on any engine design: compiling on the device would trust the same compiler.
