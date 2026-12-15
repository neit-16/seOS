# WebAssembly programs

seOS runs WebAssembly modules built for WASI Preview 1 (all of it, ADR-40). Each module runs in a process of its own, so a module that fails ends only its own command. Software built for `wasm32-wasip1` runs unchanged unless it needs signals, threads or processes; SQLite, QuickJS and ripgrep run as released (below).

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
| `run --memory 64 app.wasm` | Lets its memory grow to 64 MiB (16 by default, 1,024 at most), all of it reserved when it starts: if that much is not free, it does not start (ADR-56) |
| `run --fuel 500 app.wasm` | Its CPU limit: 500 million instructions without input or output, then it stops with code 152 (100,000 million by default, about 30 s; 0: no limit) |
| `run --engine aot app.wasm` | Runs it compiled ahead of time, about 6 times faster on computation (see "Two engines" below) |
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

All 46 calls of WASI Preview 1:

| WASI calls | In seOS |
|---|---|
| `args_*`, `environ_*` | The command's arguments; the environment it is given |
| `clock_time_get`, `clock_res_get` | Real time and the monotonic clock, in nanoseconds (the counter ticks every 42 ns on QEMU) |
| `random_get` | The system's random generator |
| `proc_exit` | The command's exit code. `proc_raise`: `ENOTSUP` (no signals) |
| `sched_yield` | Gives the CPU to another program of the same priority |
| `fd_read`, `fd_write`, `fd_pread`, `fd_pwrite`, `fd_seek`, `fd_tell`, `fd_close`, `fd_renumber` | Files, stdin, stdout, stderr and sockets. stdin, stdout and stderr can be closed and renumbered like any descriptor |
| `fd_sync`, `fd_datasync` | Write everything to the disk |
| `fd_fdstat_get`, `fd_fdstat_set_flags` | `APPEND` (every write at the end), `NONBLOCK` (a socket that would wait answers `EAGAIN`), `SYNC` (each write reaches the disk) |
| `fd_fdstat_set_rights` | `ENOTSUP`, as wasmtime: a descriptor does what it was opened for (a write through one opened for reading fails with `EBADF`), within your permissions |
| `fd_filestat_get`, `path_filestat_get`, `fd_filestat_set_size`, `fd_allocate`, `fd_filestat_set_times`, `path_filestat_set_times`, `fd_advise` | Sizes (cut or grown), times with nanoseconds, inode numbers |
| `path_open`, `fd_readdir`, `path_create_directory`, `path_remove_directory`, `path_unlink_file`, `path_rename`, `fd_prestat_*` | Only inside the directories it is given. `rename` replaces a file, or an empty directory, as POSIX |
| `path_symlink`, `path_link`, `path_readlink` | Symbolic and hard links (ADR-41), followed inside the directory a path starts from only. An absolute target is refused (`ENOTCAPABLE`); more than 40 links on one path is `ELOOP`. A hard link: not a directory, not between `/` and `/tmp`, only of your own files or of plain files you may read and write |
| `poll_oneoff` | Clocks, stdin and sockets; files and stdout are always ready |
| `sock_accept`, `sock_recv`, `sock_send`, `sock_shutdown` | only as its `net` rules allow |

A call that is not in Preview 1 answers `ENOSYS`; the module goes on.

Nothing leads out of a directory given: `..` past the directory descriptor it starts from, an absolute path, a symbolic link pointing out of it (followed one name at a time inside it; an absolute target never) or a made-up descriptor all fail with `ENOTCAPABLE` or `EBADF`. `fs` itself follows no link, for any program (ADR-41). A module also gets only what you may: files you cannot read, it cannot either.

Limits:
- **Memory:** 16 MiB by default, up to 1,024 MiB (`--memory`, `memory_mib`). Memory asked for this way is reserved at start, so the module can use all of it (ADR-56). A program, the engine and its module together, may take at most a quarter of the programs' RAM (about 49 MiB on QEMU's 256 MB machine, 230 MiB on a 1 GB one).
- **CPU:** the fuel limit above (`--fuel`, `fuel_millions`).
- **Size:** 4,000 functions per MiB of its memory, at least 10,000 and at most 1,000,000 (64,000 with the default 16 MiB). The rest are the web's limits (ADR-67): 100,000 data segments, 1,000 parameters a function, 100 memories, ... A larger module is refused, saying what it is over (for functions, that more memory allows more).
- **What `wasmi` cannot take** (a proposal it does not have, such as exceptions, or the limits) runs on `/bin/aot` instead when its compiled module (`app.aot`) is beside it and no engine was asked for; `run` says so on stderr.
- **Proposals** (ADR-65): WebAssembly 3.0's on both engines, except as below; on `/bin/wasm` (`wasmi`), SIMD and relaxed SIMD, memory64, multi-memory, tail calls, extended constants, bulk memory, reference types, custom page sizes and wide arithmetic. `/bin/aot` (Wasmtime) also has GC, exceptions and typed function references. Neither has threads or stack switching: a module that needs a proposal its engine lacks is refused when it loads.

### The specification tests

`cargo xtask spec` runs WebAssembly's own specification tests (WebAssembly/testsuite, about 65,000 checks in 287 files) on seOS, on both engines, and prints a table by proposal (ADR-65). Every check either passes or is refused when its module loads because the engine lacks the proposal, except 10 explained exceptions.

### The official test suite

`wasi-testsuite`, WebAssembly's own tests of WASI Preview 1 (72 tests: Rust, C, AssemblyScript), runs on seOS in `cargo xtask test` and `cargo xtask wasi-test`: all 72 pass, with no exception (since ADR-41; the 7 link tests failed). The 9 tests of links run a second time in a directory of `/tmp`, whose RAM file system keeps links of its own.

### Software that runs unchanged

Built from the released sources, without changing them (`cargo xtask wasi-test` builds and checks them, on test disks in `/usr/local/share/wasm-tests/apps`):

| Application | Built with | Checked |
|---|---|---|
| SQLite 3.54.1 shell (`sqlite3`) | clang for `wasm32-wasip1` and wasi-libc: `-DSQLITE_NOHAVE_SYSTEM` (no `system()` in WASI), `-DSQLITE_DEFAULT_UNIX_VFS="unix-none"` (no file locks: a module owns its directory, and a module killed while writing would leave the default's lock directory behind) | 100,000 rows; a transaction killed half-way; reopened, `PRAGMA integrity_check` says `ok` and the journal rolled it back |
| QuickJS-ng 0.18.0 (`qjs`) | clang, as its `CMakeLists.txt` builds it for WASI | A script reading, writing and appending files (`qjs --std`) |
| ripgrep 16.0.0 (`rg`) | `cargo install ripgrep --target wasm32-wasip1` | Searches in `/etc` given as `/etc` |

```
/root> run --dir /root/db:/ /usr/local/share/wasm-tests/apps/sqlite3.wasm /notes.db "CREATE TABLE n(t); INSERT INTO n VALUES ('hi'); SELECT * FROM n;"
/root> run --dir /etc:/etc /usr/local/share/wasm-tests/apps/rg.wasm --no-config daemon /etc
```

### More real software

`cargo xtask workloads` (ADR-66) builds ten programs from their released sources and runs each on both engines. Every output is compared, byte for byte, with Wasmtime's on the build machine:
- zstd, brotli and xz (liblzma);
- Lua and CPython 3.15 (the official WASI build);
- Rust's `image` with SIMD, tract with an ONNX model, RustCrypto;
- nlohmann/json with C++ exceptions;
- Go's standard library through TinyGo.

All give the same bytes on both engines. Lua and the C++ program need exceptions, which `wasmi` does not have: `run` hands them to `/bin/aot` (ADR-67).

**TinyGo: build with `-gc=boehm`** (`tinygo build -target=wasip1 -opt=2 -gc=boehm`). TinyGo's default garbage collector rescans the whole heap at each collection; with it the Go program above took 20 s on `/bin/aot` and 156 s on `wasmi`, and with `-gc=boehm` 1.1 s and 5.9 s, for the same output.

CPython needs a bigger machine than QEMU's 256 MB one: run it as `run --memory 96 --dir <its directory>:/ --env PYTHONHOME=/ python.wasm`, on a machine with 1 GB.

## Building a module

Any language with a `wasm32-wasip1` target works. In Rust:

```
rustup target add wasm32-wasip1
cargo build --release --target wasm32-wasip1
```

Copy the `.wasm` file to seOS over SSH (`scp -P 2222 app.wasm root@127.0.0.1:/root/`) and `run /root/app.wasm`. The test modules are in `tests/wasm` of the source tree and on the disk in `/usr/share/wasm`.

## A manifest: what the module is given

A file with the module's name and `.toml` beside it (`app.toml` for `app.wasm`) says what it is given, and `run` gives exactly that (`--dir`, `--env`, `--net`, `--memory` and `--fuel` are then refused):

```
# app.toml
dirs = ["/var/lib/app:/", "/tmp"]   # system path[:path the module sees]
env = ["HOME", "MODE=fast"]          # copied from yours, or as written
memory_mib = 64                      # MiB its memory may grow to (16 by default, at most 1024)
fuel_millions = 100000               # its CPU limit (0: none)
engine = "aot"                       # compiled ahead of time ("wasmi": the default)
net = ["listen tcp 8080", "connect tcp *:443"]   # earlier
```

An unknown key or a malformed line is an error: the module does not run.

## Two engines (ADR-42)

| | `wasmi` (the default) | `aot` |
|---|---|---|
| What runs | the `.wasm`, interpreted by `/bin/wasm` | its `.aot` file, compiled on a build machine, run by Wasmtime in `/bin/aot` |
| Speed on computation (`bench`) | 7 to 13 times slower than native code | 1.0 to 2.1 times |
| Who can add modules | anyone who can copy a file | anyone, but the `.aot` must be signed by a key in `/etc/aot-keys` |

Everything else is the same on both: the WASI calls, the manifest and options, files, network, memory and CPU limits, and the exit codes (134 for a trap, 152 for the CPU limit).

Compile and sign a module on the build machine, then copy both files beside each other:

```
$ cargo xtask aot app.wasm                    # writes app.aot, signed with target/aot-dev.key
$ cargo xtask aot app.wasm --key my.key       # or with your own 32-byte Ed25519 secret
$ scp -P 2222 app.wasm app.aot root@127.0.0.1:/root/
/root> run --engine aot app.wasm
```

`run app.aot` works too. `/etc/aot-keys` (root's, one public key per line, as `cargo xtask aot` prints it) lists the keys `init` trusts; it is read at boot. Test disks list the development key; release disks list none, so nothing compiled runs on them until you add a key.

When the compiled module is refused, it does not run at all (never on `wasmi` instead):

| Case | Message | Exit code |
|---|---|---|
| No `app.aot` beside `app.wasm` | `run: app.wasm: /root/app.aot: not found (compile it with cargo xtask aot, ADR-42)` | 1 |
| `app.aot` was compiled from another `.wasm` | `... app.aot: not compiled from app.wasm` | 1 |
| Not signed by a trusted key, or changed after signing | `... app.aot: not signed by a key in /etc/aot-keys; refused` | 1 |
| Compiled by another Wasmtime version or with other settings | Wasmtime's message | 1 |

Only signed bytes ever become executable: `init` checks the signature before it maps the compiled code, and that memory can never be written again.

A compiled module's process is named `aot` (`run` replaces itself with `/bin/aot`, keeping its PID): `kill aot` or `kill <pid>` stops it.

Limits:
- A module that uses `externref` (reference types beyond functions) does not compile for `aot`: Wasmtime here is built without garbage collection (deferred by the maintainer).
- `/bin/wasm`'s limits on a module's shape (one memory, the number of functions for its memory, and others) do not apply: they bound the interpreter. Wasmtime has its own. So a module with two memories runs on `aot` only.
- Fuel is counted per WebAssembly instruction on both engines, but the two engines do not count exactly alike: a `--fuel` limit stops a loop on both, not after the same instruction.

## Components: WASI Preview 2 (ADR-43)

A component is a program built for WASI 0.2 (`wasm32-wasip2` in Rust), the form edge platforms use for `wasi:http` handlers and `wasi:sockets` programs. seOS runs it on `/bin/aot`, so it must be compiled and signed like a module (`cargo xtask aot`); `run` sees it is a component and hands it over by itself.

```
$ rustup target add wasm32-wasip2
$ cargo build --release --target wasm32-wasip2
$ cargo xtask aot target/wasm32-wasip2/release/app.wasm
$ scp -P 2222 target/wasm32-wasip2/release/app.wasm target/wasm32-wasip2/release/app.aot root@127.0.0.1:/root/
/root> run --dir /root/data:/ app.wasm
```

| Interface | On seOS |
|---|---|
| `wasi:cli`, `wasi:io`, `wasi:clocks`, `wasi:random` | All of them. `exit` ends with 0 or 1 (`exit-with-code` is still unstable in WASI 0.2) |
| `wasi:filesystem` | The directories given (`--dir`, `dirs`), as for a module: nothing above them is reachable |
| `wasi:sockets` | TCP, UDP and name lookup, as the `net` rules allow (below) |
| `wasi:http` | Served (`incoming-handler`) and outgoing requests (`outgoing-handler`, `http://` and `https://`) |

The rules, limits and exit codes are a module's: `--memory`, `--fuel`, 134 for a trap, 152 for the CPU limit.

**Network rules for components.** A component connects to addresses, while a rule may name a host:
- Looking up a name is allowed when a `connect` rule names it (or `*`).
- The addresses the lookup gave can then be reached as that name.
- UDP needs its own rules (`listen udp PORT`, `connect udp HOST:PORT`, see Network).

**An HTTP component** exports `wasi:http/incoming-handler` (a library, `crate-type = ["cdylib"]`, with the `wasi` crate). `run` serves it on the port of its one `listen tcp PORT` rule, each request in a new instance with its own limits:

```
/root> run --net 'listen tcp 80' /usr/share/wasm/examples/hello_http.wasm &
/usr/share/wasm/examples/hello_http.wasm: serving wasi:http on port 80
```

Then open http://localhost:8080 on the Mac. A request that traps is answered 500 and the server goes on. Outgoing requests go only where a `connect tcp` rule allows; others fail with `HTTP-request-denied`. The example's source is `examples/wasm-http`.

`https://` requests check the server's certificate against Mozilla's roots and the system clock, as `fetch` does. To trust your own certificate authority too, put it in `/etc/ssl/ca.pem` (PEM, owned by root and writable by root only; otherwise it is ignored). A certificate that is not trusted fails the request with `TLS-certificate-error`.

**From `seos.listen`/`seos.connect` to `wasi:sockets`.** Preview 1 has no socket calls, so seOS's modules used the `seos` import module. Built for `wasm32-wasip2`, the standard library's sockets work directly and the `seos` helper is not needed:

| Preview 1 module (`wasm32-wasip1`) | Component (`wasm32-wasip2`) |
|---|---|
| `seos::listen(8000)?` | `std::net::TcpListener::bind("0.0.0.0:8000")?` |
| `seos::connect("example.com", 80)?` | `std::net::TcpStream::connect(("example.com", 80))?` |
| no UDP | `std::net::UdpSocket::bind("0.0.0.0:0")?`, with a `connect udp` rule |
| an HTTP server written by hand | `wasi:http/incoming-handler` (`examples/wasm-http`) |

The manifest stays the same (`net = ["listen tcp 8000", "connect tcp example.com:80"]`). Then compile and sign the component (`cargo xtask aot`), since components run on `/bin/aot` only.

**The official tests.** The `wasi-testsuite` has no Preview 2 set of its own. Its Rust tests, built for `wasm32-wasip2`, pass 46 of 46 as components on seOS (`cargo xtask wasi-test`).

Not offered yet:
- request bodies streamed (a body is read whole, at most 64 MiB);
- waiting on stdin and a socket in one `poll`;
- WASI 0.3.

## Running a module as a daemon

Add a block to `/etc/services`; `svcmgr` starts it at the next boot, writes its output to `/var/log/<name>.log`, and starts it again when it ends (a trap too):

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
| `listen udp 5353`, `connect udp ntp.org:123` | The same for UDP (WASI Preview 2 components only, Preview 1 has no UDP) |

Components (WASI Preview 2) connect to addresses: a name looked up through `wasi:sockets/ip-name-lookup` is allowed when a `connect` rule names it (or `*`), and then lets the component reach the addresses it gave. A UDP socket bound to port 0 (a client's) needs no `listen udp` rule; each datagram it sends needs a `connect udp` rule.

Without a rule, opening a socket fails with `EACCES`, which Rust shows as "Permission denied". The firewall (`fw`) still applies, and ports below 1024 are root's only.

A web server, as an example:

```
/root> run /usr/share/wasm/examples/web.wasm &
web: serving on port 80
```

Then open http://localhost:8080 in a browser on the Mac. Its manifest `web.toml` gives it its pages and port 80. `/usr/share/wasm/examples` also has a hit counter (`counter.wasm`, port 8081), `wc.wasm` and `grep.wasm`. Their source and a build guide are in `examples/wasm` of the source tree. `kill run` stops them (a module runs as a process named as its command: `run`, or `wasm`).

WASI Preview 1 has no call that opens a socket, so seOS adds `listen` and `connect` in the import module `seos` (ADR-38). `examples/wasm/src/lib.rs` wraps them for Rust.
