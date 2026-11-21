# ADR-38: Sockets for WebAssembly modules

**Status:** Accepted.

## Context
the earlier modules (ADR-37) could use files, but they had no network. the earlier goal is a web server written as WebAssembly that a browser on the Mac can open. A module with no network permission must not be able to open a socket.

WASI Preview 1 has calls to use sockets: `sock_accept`, `sock_recv`, `sock_send` and `sock_shutdown`. It has no call that opens one. Runtimes either preopen sockets, as wasmtime's `--tcplisten` does, or add calls of their own, as WasmEdge does.

## Decision

### Two calls of seOS's own
- The import module `seos` has two calls:
  - `listen(port, *fd) -> errno`;
  - `connect(host, host_len, port, *fd) -> errno`. The host is a name or an address. `net` resolves it and tries each address it gets (RFC 8305), as `TcpStream::connect_host` does for any program.
- The plan called them `seos_listen` and `seos_connect`. A module named `seos` with plain names says the same thing once.
- They return an ordinary descriptor in the module's table (`apps/wasm/src/files.rs`). Rust's `TcpListener::from_raw_fd` and `TcpStream::from_raw_fd` take it over. From then on the standard library works unchanged: `accept` is `sock_accept`, `read` is `fd_read`, `write` is `fd_write`, `shutdown` is `sock_shutdown`. `examples/wasm/src/lib.rs` wraps both calls.
- Everything goes through `net`, as for any process: same handles, same firewall, same rule that ports below 1024 are root's only.

### Permission: the manifest's `net` rules
- `net = ["listen tcp 8080", "connect tcp *:443"]` in the manifest, or `run --net '<rule>'` without one. The same refusal applies as for `--dir`: a manifest decides alone.
- Rules:
  - `listen tcp PORT|*`;
  - `connect tcp HOST|*:PORT|*`. The host matches the name the module passes, case aside. A name is not resolved to match an address rule, since DNS answers change.
- With no rule there is no network. `listen` and `connect` answer `EACCES` (2) before `net` is asked.
- The rules are parsed in `crates/sandbox` (`net_rule`, `Grants::may_listen`, `Grants::may_connect`), which is host tested like the path rules.
- Only TCP. UDP has no use among the examples yet.

### What was left out
- `poll_oneoff` still waits on clocks only. A module serves one connection at a time with blocking calls. An async runtime (tokio on WASI) would need descriptor subscriptions.
- `sock_recv` with `RECV_PEEK` or `RECV_WAITALL` answers `ENOSYS`. Rust's standard library uses neither.

## Rejected alternatives
- **Preopened sockets (`--tcplisten`, as wasmtime does):** they need no new import, but a module could then only listen on what it was handed at start, and could never connect out.
- **WASI Preview 2 sockets (`wasi:sockets`):** they need the component model, which `wasmi` does not run.
- **Permission checks in `net`:** `net` would need to know about modules. The check sits where the module's calls become the system's, next to the path check.

## Consequences
- A WebAssembly web server serves the Mac's browser through the host's port 8080. `examples/wasm` has it, plus a hit counter, `wc` and `grep`.
- Its speed is measured (`bench`: `wasm_http_mbps`), with no budget: `wasmi` interprets.
- This adds time and fuel limits. A module that loops while holding a port still holds it until it is killed.
