# WASI 0.2.12 interfaces (vendored)

The WIT files of WASI Preview 2, version 0.2.12, as the `wasmtime-wasi` 51.0.0 crate ships
them (`src/p2/wit/deps`, from <https://github.com/WebAssembly/WASI>). Apache-2.0 WITH
LLVM-exception (`LICENSE`). Unchanged.

`/bin/aot` implements them itself (ADR-43): `wasmtime-wasi` needs std and tokio.
The world `/bin/aot` offers is `../world.wit`.
