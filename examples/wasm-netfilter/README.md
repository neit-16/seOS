# Packet-filter plugins for seOS

Plugins for `net`'s packet filter (ADR-44): core WebAssembly modules, no WASI,
loaded with `fw plugin load` while the system runs. On the seOS disk in
`/usr/share/wasm/netfilter`.

| Plugin | Config | Does |
|---|---|---|
| `block` | One network a line (`203.0.113.0/24`, `2001:db8::/32`), `#` comments | Drops frames to and from those networks |
| `ratelimit` | N (default 100) | At most N frames a second in from each address |
| `count` | none, or `mark tcp PORT` | Logs counts every 10 s of traffic; marks a port's TCP frames (`net` logs them) |
| `faulty` | `trap` or `loop` | Fails on purpose: seOS's tests check that the network goes on |

## Writing one

`netfilter/` is a small SDK without std. A plugin is two functions:

```rust
#![no_std]
use netfilter::{DROP, PASS, Packet};

fn configure(text: &str) -> bool {
    // The config file `fw plugin load` named; false refuses it.
    true
}

fn decide(p: &Packet, now_us: u64) -> u8 {
    // p.dir (IN or OUT), p.proto (6 TCP, 17 UDP), p.src, p.dst, p.sport, p.dport, p.head
    if p.proto == 17 && p.dport == 1900 { DROP } else { PASS }
}

netfilter::export!(configure, decide);
```

with `crate-type = ["cdylib"]`. `netfilter::log` writes a line to `/var/log/fw-plugin.log`.

## Building and loading

```
cd examples/wasm-netfilter
cargo build --release --target wasm32-wasip1
scp -P 2222 target/wasm32-wasip1/release/block.wasm root@127.0.0.1:/root/
```

On seOS, as root:

```
/root> fw plugin load /root/block.wasm /root/blocked.txt
/root> fw plugin list
/root> fw plugin unload
```

A plugin runs interpreted (`wasmi`). To run it compiled (Wasmtime), compile and sign it on the
host (`cargo xtask aot block.wasm`) and copy `block.aot` beside `block.wasm`: `fw plugin load`
then uses `/bin/aot`.

In C: export `memory`, `buffer`, `filter` and optionally `init` as ADR-44 describes; the
records' layout is `netfilter/src/lib.rs`'s `Header` and `Record`.
