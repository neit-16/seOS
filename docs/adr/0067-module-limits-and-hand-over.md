# ADR-67: The web's module limits, and `wasmi` handing over to `/bin/aot`

**Status:** Accepted.

## Context

the earlier real software (ADR-66) found four programs `wasmi` would not take.

**Two were refused by the module limits seOS took from `wasmi`'s strict ones earlier** (`crates/sandbox/src/module.rs`):
- brotli has 5,076 data segments, which clang makes from its dictionary; 1,000 were allowed;
- TinyGo writes functions with 51 parameters; 32 were allowed.

The same limits allowed one memory, so `run` refused every multi-memory module. Yet the specification tests (ADR-65), which do not go through this check, show that `wasmi` runs them right.

**Two need exceptions,** which `wasmi` does not have: Lua's errors (`setjmp`/`longjmp`) and C++ exceptions.
- Its latest release, 2.0.6, still has none.
- Upstream plans them (issue #1137, still open).

## Decision

**The module limits are the web's.** These are the WebAssembly JS API's "implementation limitations", which every browser keeps:

| What | Before | Now |
|---|---|---|
| Data segments | 1,000 | 100,000 |
| Element segments | 1,000 | 10,000,000 |
| Parameters, results of a function | 32 | 1,000 |
| Globals | 1,000 | 1,000,000 |
| Tables | 100 | 100,000 |
| Memories | 1 | 100 |
| Functions | 4,000 per MiB of memory, 10,000 to 100,000 | 4,000 per MiB, 10,000 to 1,000,000 |

**What still bounds an untrusted module:**
- **A section's entries are never more than its bytes.** This is checked before `wasmparser` reserves room for them (the earlier fuzzer find).
- **Tiny functions:** at least 40 bytes on average.
- **Its RAM is its program's share** (ADR-39). An allocation over it ends that program only.
- **`wasmi` compiles a function only when it first runs.**

**`run` hands a module `wasmi` cannot take to `/bin/aot`.** It does so when all three of these hold:
- the module was compiled and signed for `/bin/aot` (`app.aot` beside `app.wasm`);
- no engine was asked for by name (`--engine`, the manifest's `engine`);
- `wasmi` refused the module: a proposal it does not have, or the limits.

`run` then says so on stderr and runs `/bin/aot` with the same command line and `--engine aot`, in the same process (`exec`, as):

```text
run: lua.wasm: bad module: exceptions proposal not enabled (at offset 0x6a1); its compiled module runs on /bin/aot
```

Wasmtime on the host validated and compiled that very module, and `init` checks its signature, so nothing unchecked runs.

A module with no `.aot` file is refused, as before. The message now begins "wasmi cannot take it:".

## Rejected alternatives

| Alternative | Why not |
|---|---|
| Exceptions written into a fork of `wasmi` | The maintainer chose the hand-over; weeks of work, and a fork to keep until upstream has them |
| Raising each limit to a fixed number that fits today's programs (10,000 data segments, 64 parameters) | The next larger program would be refused again; the web's limits are the ones software is written for |
| No limits at all | `wasmparser` and `wasmi` allocate per entry before running anything; the web's limits and the per-byte rule keep that in proportion |
| Handing over even when an engine was asked for | A user who asks for `wasmi` gets `wasmi`, or its reason |

## Consequences

- **All ten programs of ADR-66 run when started with `run`.** brotli and TinyGo run on `wasmi` itself; Lua and the C++ program run on `/bin/aot`.
- Modules with several memories run on `wasmi` through `run`.
- A module the size of the web's largest still needs the memory its functions follow: 250 MiB for a million functions.
