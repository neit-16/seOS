# ADR-44: Packet-filter plugins in WebAssembly

**Status:** Accepted.

## Context

The plan replaces eBPF (deferred earlier) with WebAssembly: one sandbox technology instead of two. A user writes a packet filter in Rust or C and loads it while the system runs, without building seOS again. `net` keeps its own rules (`fw`, ADR-32).

The plan's criteria:
- the plugin blocks correctly;
- the network keeps running when a plugin crashes;
- TCP is at most 30 % slower with a simple plugin (measured and recorded).

## Decision

### Where it hooks in

While a plugin is attached, frames wait in `net` (`servers/net/src/filter.rs`):
- **Frames in:** after the `fw` rules, before smoltcp. Frames the plugin lets through go back to the stack through a queue of their own (`passed_in`), as looped frames do.
- **Frames out:** before the card's ring. Frames the plugin lets through go to the card (`Nic::put_out`).

A waiting frame is a copy. Its ring slot goes back to `nic` at once, so a slow plugin never holds the card's rings. At most 1,024 frames wait; more get the default at once.

### The plugin's own process, batches through its session page

- The plugin runs in a process of its own: `/bin/wasm --netfilter` or `/bin/aot --netfilter` (`apps/wasm/src/netfilter.rs`, the same code on both engines). The maintainer chose both engines: `wasmi` by default, `aot` when a signed `.aot` is beside the plugin.
- **The exchange** goes through the host's 8 KiB session page with `net`, with deferred replies, as `capture` does (`abi::net::FILTER_WAIT`):
  - Each call hands back the verdicts on the last batch, then waits for the next one.
  - A batch is a `Header` (count, sequence number, the clock), then up to 60 `Record`s: direction, length, and the first 128 bytes of the frame.
  - An answer to a batch that already timed out is ignored, by its sequence number.
- **Verdicts:**
  - `PASS`;
  - `DROP`;
  - `MARK`: passed, and logged by `net`, at most 10 lines every 10 s.
- **Rights:** only root may attach (`FILTER_WAIT`), detach (`FILTER_DETACH`) or read the state (`FILTER_STATUS`). One plugin at a time.

### The plugin's interface: a core module without WASI

- **Exports:**
  - `memory`;
  - `buffer() -> i32`: at least 64 KiB the host writes into;
  - `filter(count: i32, now_us: i64)`: the batch is at `buffer`; the plugin writes each record's `verdict`.
- **Optional export:** `init(len: i32) -> i32`: the config file's text is at `buffer`; 0 accepts it.
- **The only import allowed:** `seos.log(ptr, len)`, a line to the plugin's log (`/var/log/fw-plugin.log`). A module with other imports does not link.
- **Writing one:** `examples/wasm-netfilter/netfilter` is a `no_std` SDK. The plugin writes `configure` and `decide`, and `export!` makes the exports. It builds for `wasm32-wasip1` as a `cdylib`; the plugins are 2–8 KB.

### Failure costs the default, never the network

- **What can go wrong:**
  - The plugin's process ends: a trap, or the CPU limit (fresh fuel each batch, about 0.3 s of computing).
  - It is unloaded.
  - It does not answer a batch within 100 ms.
- **What happens then:**
  - Its frames get the default: they pass, or are dropped with `--fail closed`.
  - `net` logs it, and stops filtering when the plugin is gone.
- **A plugin unloaded while it worked on a batch** is told `Closed` at its next call, rather than being attached again.

### Commands

```
fw plugin load [--fail closed] plugin.wasm [config]   # root; /bin/aot when plugin.aot is signed
fw plugin unload
fw plugin list                                         # frames seen, passed, dropped, marked, defaulted
```

## Consequences

- **The criteria, measured** (`test`, `bench`):
  - `block` drops the frames to its networks, on both engines, and they pass again once it is unloaded.
  - A plugin that traps or loops costs its default: SSH goes on through it.
  - TCP with `count`: about 6 % slower on either engine (96 → 90 MB/s; the host's link is the limit here).
- **Copying:** every frame is copied once more while a plugin is attached, and each batch is two context switches.
- **Not offered:**
  - more than one plugin at a time;
  - plugins that change frames;
  - frames beyond their first 128 bytes;
  - IPv6 extension headers beyond the first 128 bytes. The SDK reads the transport ports after IPv4 options (from the header length) and,, after IPv6 extension headers (hop-by-hop, routing, fragment, destination options).
