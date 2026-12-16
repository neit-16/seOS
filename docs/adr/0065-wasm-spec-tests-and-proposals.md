# ADR-65: The WebAssembly specification tests, and the proposals each engine has

**Status:** Accepted.

## Context

- Before this, seOS checked its engines through WASI (`wasi-testsuite`), real applications, and the two engines compared on random modules (`fuzz-engines`). Nothing checked each instruction against the specification.
- WebAssembly's own tests (WebAssembly/testsuite) are `.wast` scripts: modules, calls with their expected results, traps, and modules that must be refused. There are about 65,000 checks in 287 files.
- seOS runs the engines in its own way, which the specification tests should cover:
  - `wasmi` interprets in `no_std`, with fuel always on;
  - Wasmtime runs code compiled on the host, with no virtual memory (no guard pages, memories in the heap, bounds checked by instructions) and its own stack (ADR-42).
- The plan asks for a table by proposal and engine. It also asks that a proposal an engine does not have be refused when the module loads, never run wrong.

## Decision

**`cargo xtask spec`** runs the testsuite on seOS (QEMU, headless), on both engines. It uses the commit Wasmtime 51 pins, `44f1503`: the core (WebAssembly 3.0) and the proposals still outside it.

**On the host** (`xtask/src/spec.rs`, with `wast`, `wasmparser` and `wasm-encoder`, host-only), each `.wast` file becomes a directory of `/usr/local/share/spec` (41 MB, test disks of this command only):
- `script`: one command a line (format in `apps/wasm/src/spec.rs`), arguments and results as bit patterns;
- `mods.bin`: every module's binary, for `/bin/wasm`;
- `all.aot`: the valid modules in **one component**, each exported as `m<N>`, compiled and signed for `/bin/aot`.

**Why one component:** `/bin/aot` has one code region per process (ADR-42), and a module's tests link several modules in one store. A module compiled alone is also 137 KB at least (64 KiB alignment), 400 MB for the suite. A component holds them all in one file, and Wasmtime's `Instance::get_module` gives each back as a core module.

**On seOS, `wasm --spec <dir>` and `aot --spec <dir>`** run one file each:
- the shared part (`spec.rs`) reads the script, compares results (NaN patterns, lanes, references) and counts;
- each engine's part (`spec_wasmi.rs`, `spec_aot.rs`) loads, links and calls, and provides `spectest`.

Wasmtime compiles on the host, so a module the tests say is invalid or malformed is checked there, with `/bin/aot`'s settings, and the script carries the verdict.

**Every check has one of five outcomes:**

| Outcome | Meaning |
|---|---|
| Passed | As the specification says |
| Failed | Anything else, unless it is in `EXCEPTIONS` with its reason |
| Refused | A module was not loaded because it needs a proposal the engine does not have |
| Not run | The harness cannot express it: a module a component cannot hold (an import listed twice, 15 modules), or a value the engine has no type for |
| Skipped | It used a refused instance, or is the text format's test (`module quote`: the text parser's, not an engine's) |

**A refusal is checked too.** The host records the proposals each module needs: it validates the module with each proposal removed in turn. Each engine lists what it claims (`Engine::SUPPORTS`). Refusing a module whose needs it claims is a failure.

**The engines get the proposals their upstream has and the tests pass:**
- `wasmi`: memory64 (its cargo feature), custom page sizes and wide arithmetic, besides what it had;
- Wasmtime: its `gc` feature, for GC, exceptions, function references and non-null `externref`; also custom page sizes.

The cost: `/bin/aot` +79 KB, `/bin/wasm` +2 KB, no new crate. Neither engine has threads or stack switching in `no_std`; these are refused when the module loads.

**`EXCEPTIONS`** (each with its reason):
- the threads proposal's tests predate multi-memory and reference types: 8 of its "invalid" modules are valid WebAssembly 3.0;
- `memory_grow64` grows a memory to 50 MiB. A program's share of RAM (ADR-39) is 51 MiB on QEMU's 256 MiB machine, so the growth fails. The specification allows `memory.grow` to fail.

## Rejected alternatives

| Alternative | Why not |
|---|---|
| Running the tests on the host | They would test upstream's engines, not seOS's configuration: fuel, no virtual memory, the heap's limits, the stack |
| A `.wast` parser on seOS | A large dependency in `/bin/wasm` and `/bin/aot` for tests only; the host converts once |
| One `.aot` file per module | 400 MB, and one code region per process anyway |
| Giving `/bin/aot` several code regions | `init` change (`root_task_loc` is near its gate) for a test need |
| Counting a refused module as a failure | An engine without a proposal must refuse it; the claim list makes a wrong refusal fail |

## Consequences

- `cargo xtask spec`: about 3 minutes, plus the build; the converted files are cached by Wasmtime's compile cache (`target/aot-cache`, now `-3` files: compiled with GC on).
- The table is kept as the reference; any new failure fails the command.
- The engines take more modules: Wasmtime's GC, exceptions and typed function references, and `wasmi`'s 64-bit memories. Untrusted modules get the same limits as before (memory, fuel, functions, ADR-39).
- The legacy exceptions' text (`try`, `delegate`; 4 files) no longer parses with `wast` 263; neither engine has legacy exceptions.
