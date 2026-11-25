# WebAssembly examples for seOS

Four small Rust programs, compiled to WebAssembly (WASI Preview 1) and run by seOS's `run`
command. They are on the seOS disk in `/usr/share/wasm/examples`.

| Program | What it does | Run it on seOS |
|---|---|---|
| `web` | A web server: the files of `/www`, and `/bytes/N` (N bytes, to measure speed) | `run /usr/share/wasm/examples/web.wasm &`, then open http://localhost:8080 on the Mac |
| `counter` | An HTTP hit counter. It keeps the count in a file | `run /usr/share/wasm/examples/counter.wasm &`, then `fetch http://localhost:8081/` |
| `wc` | Counts lines, words and bytes | `echo one two | run /usr/share/wasm/examples/wc.wasm` |
| `grep` | Prints the lines that hold a text | `run --dir /etc /usr/share/wasm/examples/grep.wasm daemon /etc/services` |

## Building

You need Rust with the `wasm32-wasip1` target:

```
rustup target add wasm32-wasip1
cd examples/wasm
cargo build --release --target wasm32-wasip1
ls target/wasm32-wasip1/release/*.wasm
```

`cargo xtask disk` builds them as well and puts them on the disk.

To copy one to a running seOS: `scp -P 2222 target/wasm32-wasip1/release/wc.wasm root@127.0.0.1:/root/`.

## What a program is given

A program gets only what its manifest gives. The manifest is the `.toml` file with the same name, next to the `.wasm` file:

```
# web.toml
dirs = ["/usr/share/wasm/examples/www:/www"]   # system path : path the program sees
net = ["listen tcp 80"]                        # the only port it may listen on
memory_mib = 4
```

Without a manifest, `run` options give the same things:

```
run --dir /etc --net 'connect tcp example.com:443' app.wasm
```

With no `net` rule, a program has no network. Its calls fail with `EACCES`, which Rust shows as "Permission denied".

Network rules:

| Rule | Allows |
|---|---|
| `listen tcp 8080` | Listening on port 8080 (`listen tcp *`: any port) |
| `connect tcp example.com:443` | Connecting to that host and port. The host is matched as the program writes it |
| `connect tcp *:443` | Connecting to any host on port 443 (`*:*`: anywhere) |

seOS's firewall still applies. Ports below 1024 are for root only. Incoming connections need an `fw allow in` rule, except on port 80, which is allowed by default.

## Sockets in your own program

WASI Preview 1 has no call that opens a socket. seOS adds two in the import module `seos`: `listen` and `connect`. `src/lib.rs` wraps them, and the standard library's `TcpListener` and `TcpStream` take over the descriptor they return:

```rust
let listener = seos::listen(8000)?;           // a std::net::TcpListener
for conn in listener.incoming() { /* read and write as usual */ }

let mut s = seos::connect("example.com", 80)?; // a std::net::TcpStream
```

To use it, copy `src/lib.rs` into your project, or add this crate as a path dependency.

Now a program built for `wasm32-wasip2` (a WASI 0.2 component) needs none of this: the standard library's `TcpListener`, `TcpStream` and `UdpSocket` work through `wasi:sockets`, with the same `net` rules. See `docs/user-guide/wasm.md` (Components) and `../wasm-http` for an HTTP component.
