# ADR-43: WASI Preview 2 (components) on `/bin/aot`

**Status:** Accepted.

## Context

The edge ecosystem builds components for WASI 0.2 (`wasm32-wasip2`): `wasi:http` handlers, programs using `wasi:sockets`. the earlier goal is that they run on seOS unchanged.

- `wasmi` (`/bin/wasm`) has no component model. Wasmtime (`/bin/aot`, ADR-42) has one, and its `component-model` feature needs no std.
- Wasmtime's own WASI 0.2 host (`wasmtime-wasi`, `wasmtime-wasi-http`) needs std and tokio. It cannot run on seOS.
- Preview 1 already has seOS's rules on files and the network: directories given and resolved inside them (ADR-37, ADR-41), `net` rules (ADR-38), limits and exit codes (ADR-39). A component must get the same, not a second copy of them.

## Decision

### Components run on `/bin/aot` only, compiled and signed like modules

- `cargo xtask aot app.wasm` compiles a component as it compiles a module (`precompile_component`) and signs it the same way (ADR-42). `init` checks the signature before the code is executable.
- `run app.wasm` sees that the file is a component (the layer field of its header) and hands it to `/bin/aot` itself, as for `--engine aot`.
- `/bin/aot` finds what a component exports by name, any 0.2 version:
  - `wasi:cli/run` (a command) runs once;
  - `wasi:http/incoming-handler` is served (below).

### The interfaces are seOS's own code, on Preview 1's state

- The WIT of WASI 0.2.12 is vendored in `apps/wasm/wit/deps` (from the `wasmtime-wasi` and `wasmtime-wasi-http` 51 crates, Apache-2.0 WITH LLVM-exception). `wit/world.wit` lists what `/bin/aot` offers.
- `wasmtime::component::bindgen!` makes the host traits. `apps/wasm/src/p2*.rs` implement them, keeping Preview 1's state (`Wasi`) inside the component's state (`p2::State`):
  - `p2.rs`: `wasi:cli`, `wasi:io`, `wasi:clocks`, `wasi:random`;
  - `p2_fs.rs`: `wasi:filesystem`;
  - `p2_net.rs`: `wasi:sockets`;
  - `p2_http.rs`: `wasi:http`.
- **Files:**
  - A `wasi:filesystem` descriptor *is* a descriptor of Preview 1's table (`files::Files`): the same directories given, the same `Files::resolve` (no way above a directory descriptor, links followed inside it), the same limit of 64.
  - The path operations (`open`, `create_dir`, `rename`, links...) are shared functions of `files.rs`: both previews run the same code.
- **Network:**
  - A TCP connection or listener is a descriptor of the same table, shared with its streams; it closes when the socket and both streams are gone.
  - The rules are Preview 1's `net` rules, with UDP added:
    - `listen udp PORT`;
    - `connect udp HOST:PORT`.
  - `sandbox::Grants::may_resolve`: a name may be looked up (`ip-name-lookup`) when a `connect` rule names it. An address that lookup gave is then reachable as that name, since Preview 2 connects to addresses while rules may name hosts.
- **Limits:**
  - Memory: `StoreLimits`, as for modules.
  - CPU: fuel in bursts, refilled on input or output. The functions `bindgen!` makes see only the state, and fuel is the store's, so the stream and poll functions are defined again with `func_wrap` (`refuel`), which can set the store's fuel.
  - Exit codes: a trap ends with 134 and the CPU limit with 152, as for modules.
- **Unstable parts** of WASI 0.2.12 (`@unstable`: `exit-with-code`, informational responses) are not linked.

### `wasi:http`

- **Served:**
  - A component exporting `incoming-handler` is served on the port of its one `listen tcp PORT` rule. The right to listen is the same rule as for any socket.
  - Each request runs in a new store, with its own fuel and memory, as `wasmtime serve` does.
  - HTTP/1.1, one request per connection.
  - A request that traps is answered 500, and the next request is served.
- **Outgoing:**
  - HTTP/1.1, to hosts a `connect tcp` rule allows, by the name the component gives.
  - The request goes out when the component asks for the response, so its body is complete by then.
  - `http://`, and `https://` through `crates/tls`: Mozilla's roots, plus the authorities in `/etc/ssl/ca.pem` when root owns it and nobody else may write it. A refused certificate is `TLS-certificate-error`.
- Headers and bodies live in the store; a body holds at most 64 MiB.

### `exec` in `init` (the maintainer's choice)

- `run` replaces itself with `/bin/aot` (`SpawnHeader::exec`) instead of waiting for it (ADR-42 had a tied child): about 1.3 MB less per compiled module.
- The new program takes the PID, parent, children, terminal, console, user and daemon mark, and is named `aot`.
- `fs` forgets the tokens of a process that ended. So the program replaced waits, unseen and never replied to, until the new one has redeemed its standard streams' tokens (`init::EXEC_DONE`, sent by libos before `main`), or ends.

## Consequences

- Components built with `wasm32-wasip2` (Rust) or the `wasi` crate run unchanged, as long as their imports are in the world. A missing interface fails to link, with Wasmtime naming it.
- The official `wasi-testsuite` has no Preview 2 set. Its Rust tests built for `wasm32-wasip2` (`tests/wasi-testsuite-p2`) pass 46 of 46 as components.
- `/bin/aot` grows from 527 KiB to about 1.3 MiB, and to about 2 MiB with TLS. The maintainer raised the budgets: `/bin/aot` to 4 MiB, `/bin` to 8 MiB.
- What is not offered yet:
  - `wasi:http` request bodies streamed rather than read whole;
  - `poll` on stdin together with sockets (stdin is reported ready);
  - WASI 0.3 (async).
