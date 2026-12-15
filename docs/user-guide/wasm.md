# WebAssembly apps

seOS runs apps built for WebAssembly with WASI (`wasm32-wasip1`, and WASI 0.2 components). Each app runs in its own process: if it crashes, only it stops.

An app gets nothing you did not give it: no files, no network, and limited memory and CPU.

## Run an app

```
/root> run /usr/share/wasm/hello.wasm a b
hello from wasm
```

| Option | Gives the app |
|---|---|
| `--dir /data` | The folder `/data`. `--dir /data:/` shows it as `/` inside the app. Repeat for more. |
| `--env NAME`, `--env MODE=fast` | An environment variable, copied from yours or as written. Without `--env`, the app gets your whole environment. |
| `--net 'listen tcp 8080'` | Network access (see "Network" below). Repeat for more. |
| `--memory 64` | Up to 64 MiB of memory (default 16, at most 1,024). It is reserved at start: if it is not free, the app does not start. |
| `--fuel 500` | A CPU limit: 500 million instructions without input or output, then it stops (default about 30 s; `0`: no limit). |
| `--engine aot` | The fast engine (see "Two engines"). |

It works in pipes (`run app.wasm | grep x`) and over SSH (`ssh -p 2222 root@localhost run /usr/share/wasm/hello.wasm`).

**Exit codes:**
- the app's own code (`exit(n)`, or 0 at the end of `main`);
- 134 if it crashes (a "trap");
- 152 if it hits its CPU limit;
- 1 if the file is missing, is not WebAssembly, or is too large. The message says why.

## A manifest instead of options

Put `app.toml` next to `app.wasm`. `run` then gives the app exactly what it says, and refuses the options above.

```
# app.toml
dirs = ["/var/lib/app:/", "/tmp"]
env = ["HOME", "MODE=fast"]
memory_mib = 64
fuel_millions = 100000
engine = "aot"
net = ["listen tcp 8080", "connect tcp *:443"]
```

A wrong key or line is an error, and the app does not run.

## Files

An app sees only the folders it was given, and only what your user may read or write there. It cannot leave them: `..` past the top, absolute paths and links that point outside all fail.

## Network

An app has no network unless you give it rules:

| Rule | Allows |
|---|---|
| `listen tcp 8080` | Listening on port 8080 (`*`: any port) |
| `connect tcp example.com:443` | Connecting to that host and port |
| `connect tcp *:443` | Any host on port 443 (`*:*`: anywhere) |
| `listen udp 5353`, `connect udp ntp.org:123` | The same for UDP (components only) |

Without a rule, opening a socket fails with "Permission denied". The firewall still applies, and ports below 1024 are for root only.

Example: a web server.

```
/root> run /usr/share/wasm/examples/web.wasm &
web: serving on port 80
```

Open http://localhost:8080 on the Mac. `kill run` stops it. More examples are in `/usr/share/wasm/examples`. Their source is in `examples/wasm`.

WASI Preview 1 has no call to open a socket, so seOS adds `listen` and `connect` (see `examples/wasm/src/lib.rs`). Components use the normal `std::net` instead.

## Two engines

| | `wasmi` (default) | `aot` (Wasmtime) |
|---|---|---|
| Runs | the `.wasm` file, interpreted | an `.aot` file, compiled on your computer |
| Speed | slower | 1.4 to 9 times faster |
| Needs | nothing | a signature from a key seOS trusts |

Everything else is the same on both: files, network, limits, exit codes.

If `wasmi` cannot run an app (for example, it uses exceptions, as Lua and C++ do), `run` switches to `aot` by itself, if the `.aot` file is there.

### Use the fast engine

The release image trusts no key, so the first time:

1. On your computer, in the seOS source tree, make a key: `head -c 32 /dev/urandom > my.key`. Keep it secret.
2. Compile and sign the app: `cargo xtask aot app.wasm --key my.key`. It writes `app.aot` and prints `signed by <public key>`.
3. On seOS, as root, add that public key as a line in `/etc/aot-keys`, then reboot.
4. Copy both files next to each other: `scp -P 2222 app.wasm app.aot root@localhost:/root/`.
5. Run it: `run --engine aot app.wasm`.

Only signed code can ever run: seOS checks the signature before it runs the compiled code.

If the `.aot` file is missing, was built from another `.wasm`, or is not signed by a trusted key, `run` says so and does not run the app.

## Components (WASI 0.2)

Components are the newer form of WASI apps, used for HTTP handlers and sockets. They run on the fast engine only, so compile and sign them as above.

```
$ cargo build --release --target wasm32-wasip2
$ cargo xtask aot target/wasm32-wasip2/release/app.wasm --key my.key
```

seOS supports `wasi:cli`, `wasi:io`, `wasi:clocks`, `wasi:random`, `wasi:filesystem`, `wasi:sockets` (TCP, UDP, name lookup) and `wasi:http`.

**An HTTP component** is served on the port of its `listen tcp` rule. Each request gets a fresh copy of the component:

```
/root> run --net 'listen tcp 80' /usr/share/wasm/examples/hello_http.wasm &
```

If a request crashes, the client gets a 500 error and the server goes on. HTTPS requests check certificates like `fetch` does; to add your own authority, put it in `/etc/ssl/ca.pem`.

Not supported yet: streamed request bodies (a body is read whole, up to 64 MiB), and WASI 0.3.

## Run an app as a service

Add a block to `/etc/services`. It starts at the next boot and restarts when it stops. Its output goes to `/var/log/<name>.log`.

```
[daemon beat]
binary = /bin/wasm
args = /usr/share/wasm/beat.wasm
user = root
```

## Build an app

Any language that targets `wasm32-wasip1` works. In Rust:

```
rustup target add wasm32-wasip1
cargo build --release --target wasm32-wasip1
scp -P 2222 target/wasm32-wasip1/release/app.wasm root@localhost:/root/
```

Tips:
- **TinyGo:** build with `-gc=boehm`. The default garbage collector is about 12 times slower.
- **CPython:** run it with `run --memory 96 --dir <its folder>:/ --env PYTHONHOME=/ python.wasm`, on a VM with 1 GB.

## Limits

- **Memory:** an app may use at most a quarter of the memory left for programs (about 230 MiB on a 1 GB VM).
- **Not supported:** threads, signals, starting other processes.
- **WebAssembly features:** most of WebAssembly 3.0, on both engines. Garbage collection and exceptions are on `aot` only.

## How it is tested

- All 72 tests of the official WASI test suite pass, on both engines.
- WebAssembly's own specification tests (about 65,000 checks) pass on both engines, apart from features an engine does not have and 10 explained cases.
- Real programs give the same output as Wasmtime on a Mac: SQLite, QuickJS, ripgrep, zstd, brotli, xz, Lua, CPython, an image library, an ONNX model, RustCrypto, C++ with exceptions, Go (TinyGo).

Developers run these with `cargo xtask wasi-test`, `spec` and `workloads` ([developer guide](../os-dev/guide.md)).
