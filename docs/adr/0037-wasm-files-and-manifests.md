# ADR-37: WebAssembly modules with files, manifests and as daemons

**Status:** Accepted.

## Context
the earlier modules (ADR-36) could print, read their arguments and the clock, and nothing else. the earlier goal is files within what a module is given, and modules run as services. The criterion is that every way out of a given directory fails: `../../etc/users`, a symbolic link, a made-up descriptor.

## Decision

### Directories given, WASI's way
- A module is given directories as WASI "preopens": descriptors 3, 4... each with the path the module sees (`fd_prestat_get`, `fd_prestat_dir_name`).
- wasi-libc, which Rust's and C's standard libraries use, maps absolute paths onto them. `/count` is the file `count` in the directory the module sees as `/`.
- `/bin/wasm` keeps the module's descriptor table (`apps/wasm/src/files.rs`):
  - a directory is the given directory it lies in plus its components below it;
  - a file is an open `fs` handle and its position.
- Offered calls:
  - `path_open`, `fd_read`, `fd_write`, `fd_seek`, `fd_close`, `fd_readdir`;
  - `fd_filestat_get`, `path_filestat_get`, `fd_fdstat_get`;
  - `path_create_directory`, `path_remove_directory`, `path_unlink_file`;
  - `poll_oneoff` for sleeping (clock subscriptions only).
- Every right is granted on a descriptor (`fd_fdstat_get`). What a descriptor can do is decided by this table and by `fs`'s permissions, not by WASI's rights bits.

### Nothing leads out
- Every path goes through `sandbox::join` (`crates/sandbox`, host tested), which works below the given directory's root:
  - `..` steps back but never above the root;
  - an absolute path or a NUL byte is refused (`ENOTCAPABLE`, 76).
- A descriptor is an index into the module's own table. One that is not there is `EBADF`; a file used as a directory is `ENOTDIR`.
- Symbolic links: `fs` follows none. `ext2` reads a link's inode as `Kind::Other`, so a path through one is `ENOTDIR`.
  - The test disk keeps a real link out of a given directory (`/usr/share/wasm/box/out -> /etc`) to prove it.
  - Making that disk showed two xtask tree walks that followed links into the Mac's own `/etc` (`set_times`, `set_owners`). Neither changed anything, because the files are root's. Both now leave links alone.
- `fs` still checks the user's permissions on every open: a module run by bob reaches only what bob may.

### Manifests
- `app.toml` beside `app.wasm` (same name, `.toml`) lists what the module is given:
  - `dirs = ["/var/lib/app:/"]` (system path, path the module sees);
  - `env = ["HOME", "MODE=fast"]` (copied, or as written);
  - `memory_mib = 4` (at most 16).
- A TOML subset read by `sandbox::manifest`: unknown keys and malformed lines are errors, not ignored.
- With a manifest, `run` gives exactly what it says. `--dir` or `--env` with it is refused: the manifest decides alone.
- Without one, `run --dir path[:as] --env NAME[=value]` gives what the caller names. With neither, the module gets the caller's environment and no directory, as.

### Daemons
- A WebAssembly daemon is an ordinary `[daemon name]` block in `/etc/services` with `binary = /bin/wasm` and `args = /path/app.wasm`. Its manifest gives its directories. `svcd` starts it again when it ends, a trap included.
- Nothing new in `svcd`.

## Rejected alternatives
- **Path checks in `fs`, a chroot per process:** `fs` would need a second notion of root per client. The check belongs where the module's paths are turned into the system's, in one place, host tested.
- **Following WASI's rights bits:** they are advisory in practice (wasi-libc grants all), and a second permission system next to `fs`'s.
- **A real TOML parser crate:** a dependency for three keys.

## Consequences
- A module can keep state (files) and run unattended (daemon, sleeping with `poll_oneoff`).
- Modules still have no sockets and no time limits.
- `crates/sandbox` holds the escape rules and the manifest reader, with unit tests. The QEMU test runs a module that tries nine ways out and expects every one blocked.
