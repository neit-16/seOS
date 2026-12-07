# ADR-56: A module's memory reserved at start

**Status:** Accepted.

## Context

- **ADR-39:** memory a module asks for by name (`memory_mib` in its manifest, `run --memory`) is taken when it starts; a module that cannot have it does not start. `/bin/wasm` checked this by reserving the amount in its heap and freeing it again.
- **Both engines keep a module's memory in the process heap** (no virtual memory, ADR-12):
  - `wasmi` in a `Vec` grown with `try_reserve`, which doubles its capacity;
  - Wasmtime in a `Vec` too (`MallocMemory`: `memory_reservation(0)`), copied to a larger one on growth.
- **Measured** (QEMU 256 MB, one program may take about 49 MiB): with `--memory 40`, a module reached 32 MiB on `wasmi` and 30 MiB on Wasmtime; with `--memory 46`, `wasmi` was admitted and stopped at 32. Growing past half of what the process may take asks for the double (`wasmi`) or for the old and the new memory at once (Wasmtime).

## Decision

- **Memory asked for by name is the module's memory's capacity from the start.** The memory then grows in place up to its limit: no doubling, no copy.
  - Wasmtime: `memory_reservation_for_growth` = the limit, set in `/bin/aot` per run. Wasmtime does not check it against compiled modules (`check_tunables` ignores it), so `.aot` files are unchanged.
  - `wasmi`: `vendor/wasmi_core` (through `[patch.crates-io]`) adds `GROWTH_RESERVATION`, the capacity a new memory buffer takes at once; `/bin/wasm` sets it before it instantiates a module. Three lines in `ByteBuffer::new`.
- **Memory not asked for by name** (the 16 MiB default) is grown as before: a small module costs no more (budget: 1 MB a small module).
- A module whose reservation cannot be met does not start, with the engine's message. `/bin/wasm`'s own check stays first, for its clearer message.

## Rejected alternatives

- **Exact growth (`try_reserve_exact`) without a reservation:** no doubling, but each growth may copy the whole memory (old and new at once), and repeated growth costs a copy each time.
- **Raising the quarter share or `HEAP_MAX`:** does not help: the module still stops at half of it. Larger machines are a separate decision.
- **A static buffer through `wasmi`'s `Memory::new_static`:** only for memories the host creates; modules define their own.

## Consequences

- With `--memory 40`: 36–39 MiB reached on both engines (a Rust module keeps 1–2 MiB for its own allocator). With more than the process may take (`--memory 46` on `wasmi`, 44 on Wasmtime), the module does not start: "failed to instantiate memory" / "failed to allocate ... memory_reservation_for_growth".
- A module asking for memory by name holds all of it while it runs, used or not: the promise of ADR-39, now kept.
- Wasmtime reserves for each memory of a component: a component with several memories reserves the limit for each.
- A seOS-only patch to `wasmi_core` (`docs/deps.md`): upstream `wasmi` on an operating system with virtual memory does not need it.

## Effect on simplicity, resources and speed

- Three lines in the vendored crate, one in each engine's start.
- RAM: what a module asked for, from its start (it already had to be free at its start).
- Speed: no copies while a module grows to its limit.
