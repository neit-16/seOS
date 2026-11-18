# Writing a program

Programs use `libos` only (ADR-4): no seL4 types, no `std`. A whole program:

```rust
#![no_std]
#![no_main]

use core::time::Duration;
use libos::println;

libos::entry!(main);

fn main(args: libos::Args) -> i64 {
    let who = args.get(1).unwrap_or("world");
    println!("Hello, {who}!");
    libos::sleep(Duration::from_millis(500)).ok();
    println!("{} s since 1970", libos::wall_clock().unwrap_or(0));
    0 // the exit code
}
```

## Building and installing

A program is its own crate under `apps/` (see `apps/sample`: 20 lines), added to the workspace members and to the app list in `xtask` (`cargo_app`). It builds to `target/aarch64-sel4/release/<name>.elf`, a static ELF.

Programs live on the disk. Installing one is copying it into `/bin` (or any directory in `PATH`): `cargo xtask disk` puts `/bin` and `/etc` in a fresh QEMU disk image (`install_programs` in xtask lists what goes there), and in the running system `cp /home/sample /bin/hi` installs the sample under the name `hi`. A program outside `PATH` runs with its path: `./sample`. Commands that share code can live in one multi-call binary with a `#!/bin/<binary>` stub per command (ADR-11; `apps/coreutils/commands.txt` drives the stubs of `/bin/core`).

After changing a program, `cargo xtask disk` (QEMU) or `cargo xtask image` / `vbox-test` (VirtualBox) rebuild the disk; `cargo xtask run` keeps an existing QEMU disk.

## The API

| Area | Items |
|---|---|
| Entry | `entry!`, `Args` (`get`, `iter`), `exit` |
| Environment | `var`, `vars`, `cwd`, `set_cwd`, `absolute` |
| Console and streams | `print!`, `println!`, `eprintln!`, `read_line`, `read_stdin`, `write_stdout`, `set_raw`, `terminal_size`; `stdio::{fd, set_fd, Fd}` (fd 0-2: the console or an `fs` handle); `stdio::{read_mouse, Mouse, stdin_pending}` (pointer events, `docs/ipc/ui.md`) |
| Processes | `spawn`, `Command` (`arg`, `args`, `envs`, `cwd`, `stdin`, `stdout`, `stderr`, `focus`, `user`, `spawn`), `Stdio`, `which`, `wait`, `getpid`, `Pid`, `ids`, `Ids` |
| Files | `fs::File` (`open`, `create`, `append`, `read`, `read_to_end`, `write_all`, `seek`, `metadata`, `handle`), `fs::{read, read_to_string, write, metadata, read_dir, create_dir, remove_file, remove_dir, rename, sync, statfs, pipe}` |
| Time | `now` (monotonic, no system call), `sleep`, `wall_clock`; `random` |
| Network | `net::TcpStream` (`connect` with a timeout, `read`, `write`, `write_all`, `set_read_timeout`), `net::TcpListener` (`bind`, `accept`), `net::UdpSocket` (`bind`, `send_to`, `recv_from`, `set_read_timeout`), `net::resolve`; addresses are `core::net::{Ipv4Addr, SocketAddrV4}` |
| System (`libos::sys`, counted apart, maintainer decision) | `ps`, `meminfo`, `kill`, `services`, `restart_service`, `shutdown`, `reboot`, `pci_devices`, `net_info`, `ping`; for drivers `map_pci`, `pci_irq`, `dma_alloc` |
| Memory | heap (`alloc`: `Vec`, `Box`, `String`, `try_reserve` to see out-of-memory), `grow` |
| Handles | `Handle` (`read`, `write`, `control`, `call`, `from_slot`), `connected`, `connect_shm` |
| Errors | `Error`, `Result` |

Relative paths are taken from the current directory. A child gets this program's environment, current directory and streams unless `Command` says otherwise; `Stdio::Handle(file.handle())` passes a file or pipe end. Example: `ls | wc -l` by hand:

```rust
let (r, w) = libos::fs::pipe()?;
let ls = libos::Command::new("ls").stdout(libos::Stdio::Handle(w.handle())).spawn()?;
let wc = libos::Command::new("wc").arg("-l").stdin(libos::Stdio::Handle(r.handle())).focus(false).spawn()?;
drop((r, w)); // our ends: the children have their own
libos::wait(ls)?;
libos::wait(wc)?;
```

103 public items in the application API (methods included) and 13 in `libos::sys`; the budget for the first release is 80 for the application API. Raw seL4 calls for servers are `libos::sel4`. Every fallible call returns `libos::Result`.

A panic prints its message on stderr and exits with code 101. A fault (bad memory access, executing data) is reported by `init`, which then ends the program; others keep running.
