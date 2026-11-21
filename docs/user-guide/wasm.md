# WebAssembly programs

seOS runs WebAssembly modules built for WASI Preview 1. Each module runs in a process of its own, so a module that fails ends only its own command.

## Running a module

```
/root> run /usr/share/wasm/hello.wasm a b
hello from wasm
arg 0: /usr/share/wasm/hello.wasm
arg 1: a
arg 2: b
/root> echo $?
3
```

| Command | What it does |
|---|---|
| `run <module.wasm> [args]` | Runs the module. Its arguments are the path, then `args`. The exit code is the module's own (`exit(n)` in it), 0 when it returns from `main` |
| `run --dir /data:/ app.wasm` | Gives the module the directory `/data`, seen as `/` inside it (`--dir /data` alone: seen as `/data`). Repeat for more |
| `run --env NAME --env MODE=fast app.wasm` | Gives it environment variables: copied from yours, or as written. Without `--env` (and no manifest), it gets your whole environment |
| `run --net 'listen tcp 8080' app.wasm` | Gives it network access (see "Network" below). Repeat for more rules |
| `wasm <module.wasm> [args]` | The same (`run` is another name for `/bin/wasm`) |

It works in the console, in a Terminal window, in pipes (`run app.wasm | grep x`) and over SSH (`ssh -p 2222 root@127.0.0.1 run /usr/share/wasm/hello.wasm`).

When something goes wrong:

| Case | Message | Exit code |
|---|---|---|
| The module traps (`unreachable`, a division by zero, a bad memory access...) | `run: <path>: trap: ...` | 134 |
| The file is not a WebAssembly module | `run: <path>: not a WebAssembly module` | 1 |
| The module is malformed or too large for the limits | `run: <path>: bad module: ...` | 1 |
| The file does not exist | `run: <path>: NotFound` | 1 |

## What a module can do

| WASI call | In seOS |
|---|---|
| `fd_write` to stdout (1) and stderr (2) | Yes: the console, a pipe, a file or the SSH session |
| `args_get`, `environ_get` (and their sizes) | Yes: the command's arguments and the shell's environment |
| `clock_time_get` | Real time (to the second) and the monotonic clock (nanoseconds) |
| `random_get` | Yes: the system's random generator |
| `proc_exit` | Yes: the command's exit code |
| Files and directories (open, read, write, seek, list, create, remove) | only inside the directories it is given |
| Reading stdin | earlier |
| Sleeping (`std::thread::sleep`) | earlier |
| Sockets (TCP: listen, accept, connect, read, write, shut down) | only as its `net` rules allow |

Nothing leads out of a directory given: `..` past it, an absolute path, a symbolic link (seOS follows none) or a made-up descriptor all fail. A module also gets only what you may: files you cannot read, it cannot either.

Limits: at most 16 MiB of memory a module, 10,000 functions, one memory. There is no time limit yet (Ctrl+C ends a module that loops).

## Building a module

Any language with a `wasm32-wasip1` target works. In Rust:

```
rustup target add wasm32-wasip1
cargo build --release --target wasm32-wasip1
```

Copy the `.wasm` file to seOS over SSH (`scp -P 2222 app.wasm root@127.0.0.1:/root/`) and `run /root/app.wasm`. The test modules are in `tests/wasm` of the source tree and on the disk in `/usr/share/wasm`.

## A manifest: what the module is given

A file with the module's name and `.toml` beside it (`app.toml` for `app.wasm`) says what it is given, and `run` gives exactly that (`--dir` and `--env` are then refused):

```
# app.toml
dirs = ["/var/lib/app:/", "/tmp"]   # system path[:path the module sees]
env = ["HOME", "MODE=fast"]          # copied from yours, or as written
memory_mib = 4                       # at most 16
net = ["listen tcp 8080", "connect tcp *:443"]   # earlier
```

An unknown key or a malformed line is an error: the module does not run.

## Running a module as a daemon

Add a block to `/etc/services`; `svcd` starts it at the next boot, writes its output to `/var/log/<name>.log`, and starts it again when it ends (a trap too):

```
[daemon beat]
binary = /bin/wasm
args = /usr/share/wasm/beat.wasm
user = root
```

`beat.wasm` and its manifest `beat.toml` are on the disk as an example: it counts in `/var/lib/beat/count` every second.

## Network

A module has no network unless it is given some, by `net` in its manifest or by `--net`:

| Rule | Allows |
|---|---|
| `listen tcp 8080` | Listening on port 8080 (`listen tcp *`: any port) |
| `connect tcp example.com:443` | Connecting to that host and port. The host must be written as the module writes it |
| `connect tcp *:443` | Any host on port 443 (`*:*`: anywhere) |

Without a rule, opening a socket fails with `EACCES`, which Rust shows as "Permission denied". The firewall (`fw`) still applies, and ports below 1024 are root's only.

A web server, as an example:

```
/root> run /usr/share/wasm/examples/web.wasm &
web: serving on port 80
```

Then open http://localhost:8080 in a browser on the Mac. Its manifest `web.toml` gives it its pages and port 80. `/usr/share/wasm/examples` also has a hit counter (`counter.wasm`, port 8081), `wc.wasm` and `grep.wasm`. Their source and a build guide are in `examples/wasm` of the source tree. `kill run` stops them (a module runs as a process named as its command: `run`, or `wasm`).

WASI Preview 1 has no call that opens a socket, so seOS adds `listen` and `connect` in the import module `seos` (ADR-38). `examples/wasm/src/lib.rs` wraps them for Rust.
