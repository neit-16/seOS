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
| Files, directories, sockets, reading stdin | Not yet: the call answers `ENOSYS` (52), or a file open fails with an error; the module goes on |

Limits: at most 16 MiB of memory a module, 10,000 functions, one memory. There is no time limit yet (Ctrl+C ends a module that loops).

## Building a module

Any language with a `wasm32-wasip1` target works. In Rust:

```
rustup target add wasm32-wasip1
cargo build --release --target wasm32-wasip1
```

Copy the `.wasm` file to seOS over SSH (`scp -P 2222 app.wasm root@127.0.0.1:/root/`) and `run /root/app.wasm`. The test modules are in `tests/wasm` of the source tree and on the disk in `/usr/share/wasm`.
