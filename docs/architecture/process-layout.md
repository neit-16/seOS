# Process layout and the init contract

earlier, extended (sessions, servers), earlier (`fs`, driver services), earlier (programs from the disk, environment, standard streams) and earlier (users, service manager, system log). Constants live in `crates/abi` (shared by `init` and `crates/rt`); the process manager is `servers/init/src/process.rs`.

## Address space

| Virtual address | Contents | Rights |
|---|---|---|
| ELF segments (link address, `0x20_0000` today) | Program image, copied page by page from the ELF | From the segment flags: `R`, `RX` or `RW`. A page that would be both writable and executable is refused (`SpawnError::WriteExecute`) |
| `0x20_0000_0000` (`SHM_INIT`) | Session with `init`: 4 KiB (`spawn` arguments) | `RW` |
| `0x20_0001_0000` (`SHM_UI`) | Session with `ui`: 16 KiB (console data) | `RW` |
| `0x20_0002_0000` (`SHM_CONNECT`) | Session with the server given to `spawn(.., connect)`: 64 KiB | `RW` |
| `0x20_0003_0000` (`SHM_FS`) | Session with `fs`: 64 KiB (paths, file data, directory records) | `RW` |
| `0x20_0004_0000` (`SHM_NET`) | Session with `net`: 8 KiB (socket data; small so a process stays within 256 KiB) | `RW` |
| `0x20_0005_0000` (`SHM_USB`) | Session with `usb`: 64 KiB (one transfer's data), only in programs connected through `init::USB_CONNECT` (root) | `RW` |
| `0x30_0000_0000` (`SESSIONS`) | Servers only: client `i`'s session region at `SESSIONS + i * 64 KiB` | `RW` |
| `0x40_0000_0000`… | Servers only: `ui`'s page shared with `init` (`UI_PAGE`), device registers (`UART`, `RTC`, `GPIO`), `devices`' view of PCIe bus 0 (`ECAM`, 1 MiB), `fs`'s page shared with `init` (`FS_PAGE`), `devices`' page shared with `init` (`DEV_PAGE`: `init`'s wake-up time, owed replies), the system log ring (`LOG`, 64 KiB, `fs`), the `BlkPage` (`blk::PAGE_AT`, `blk` and `fs`), the `HidPage` (`usb::PAGE_AT`, `usb` and `ui`) | `RW` / device |
| `0x50_0000_0000` (`DMA`) | Servers only: physically contiguous RAM from `DMA_ALLOC`: 2 MiB (one large page), or less in small pages (headless builds, `net` 1 MiB; `devices` 32 KiB for a virtio-rng; `usb` 512 KiB). `blk` and `fs` (ADR-48): the disk region instead, `init`'s, 2 MiB (512 KiB headless), mapped in both | `RW` |
| `0x51_0000_0000` (`MMIO`) | Servers only: PCI device registers from `MAP_PCI`, one BAR after another | device |
| `0x10_0000_0000` (`HEAP_BASE`) upward | Heap, grown by `GROW` requests, at most 1 GiB | `RW` |
| `0x7f_000f_0000`..`0x7f_0010_0000` | Stack, 64 KiB; `sp` starts at `STACK_TOP` = `0x7f_0010_0000` | `RW` |
| `0x7f_000e_f000` | Guard page: never mapped, a stack overflow faults | — |
| `0x7f_0011_0000` (`IPC_BUFFER`) | seL4 IPC buffer | `RW` |
| `0x7f_0012_0000` (`ARGS`) | NUL-terminated strings, length in `x0` at entry, in three sections separated by a string holding only byte `0x1e`: the arguments (the name typed first), the environment (`KEY=VALUE`), the settings (`cwd=/path`; `stdin=`, `stdout=`, `stderr=` each `console` or `fs:<token>`, ADR-22). Missing sections: no environment, `/`, the console | `R` |
| `0x58_0000_0000` (`EXEC`) | The image of a program this process is starting (`EXEC_BUFFER`), freed by `SPAWN`; at most 4 MiB | `RW` |
| `0x5a_0000_0000` (`SCRATCH`) | Memory needed for a moment (`SCRATCH`, Argon2's 8 MiB in `login` and `sshd`), back in the pool when the program asks for none; at most 16 MiB | `RW` |

All pages without `X` are mapped `ExecuteNever` (W^X enforced by the CPU). Stack, IPC buffer and arguments share one last-level page table, so a process needs 6 page tables plus its root VSpace. Everything is mapped at `spawn`: no demand paging (ADR-12).

## Caps

Each process has its own CNode of 64 slots (`CNODE_BITS = 6`):

| Slot | Cap |
|---|---|
| 1 `CAP_INIT` | Handle to `init` (process services), badge = process index |
| 2 | Free since with MCS the fault endpoint (`init`'s, with `FAULT_BADGE` set, so `init` tells faults from requests) is copied into the TCB (ADR-47). earlier, `blk` and `fs` only: a send cap to the other's notification (`blk::CAP_PEER`, ADR-48). earlier, `usb` only: a send cap to `ui`'s notification (`usb::CAP_UI`, ADR-49) |
| 3, 4, 5 | stdin, stdout, stderr: handles to `ui` (handles 0, 1, 2) |
| 6 `CAP_DEVICES` | Handle to `devices` (time, randomness) |
| 7 `CAP_SERVE` | The process's own endpoint: every process can be a server; clients connected to it send here |
| 8 `CAP_CONNECT` | Handle to the server given to `spawn(.., connect)` |
| 9 `CAP_FS` | Handle to `fs` (files, docs/ipc/fs.md) |
| 10 `CAP_NET` | Handle to `net` (sockets, docs/ipc/net.md) |
| 13 `CAP_USB` | Handle to `usb` (USB pipes, docs/ipc/usb.md), once `init::USB_CONNECT` gave one (root only) |
| 16-25 | Servers only: IRQ handler (`ui`: UART; `devices`: GPIO power button; `blk`: the NVMe disk's INTx line; `usb`: the xHCI controller's INTx line), send cap to the bound notification (`devices`' timer thread signals it), SMC cap (`devices`, PSCI power off/reset, ADR-20), send cap to `fs`'s notification (`devices`, for `ALARM`), send cap to `init`'s notification (`devices`, `CAP_INIT_ALARM`: the service manager's restart timer), send cap to `net`'s notification (`devices`, `CAP_NET_ALARM`), send cap to `usb`'s notification (`devices`, `CAP_USB_ALARM`: key repeat, command and transfer timeouts), send cap to `ui`'s notification (`devices`, `CAP_UI_ALARM`: `ui`'s own timers); ADR-47, `devices` only: its timer thread's TCB (19), scheduling context (26), `SchedControl` (27) and arm notification (28) |
| 32-63 | Reply objects (MCS, ADR-47): each request binds its caller to one, a deferred request keeps it. Services have theirs from the start; a program that serves asks for them (`init::REPLIES`). `init` keeps the originals |

Servers have a notification bound to their thread; IRQs, timer wake-ups and `init`'s log signal arrive on the same wait as requests, with `NOTIFY_BADGE` set. Now `ui` gets `NOTIFY_USB` (64) when `usb` put input events in the `HidPage`; `usb` gets `NOTIFY_IRQ` (the xHCI controller), `NOTIFY_TIMER` (its alarm) and `NOTIFY_CLIENTS` (a connected program ended, bits in `HidPage::ended`).

## Identity

Every process has a user id, a group id and a real user id, kept by `init` and inherited by its children. `init` puts the uid in bits 32-47 of the badge of every server handle it mints (`ipc::badge_with_uid`), so `fs` and `devices` read the caller's identity from the badge and never from the message (ADR-6). Only a process with uid 0 may give a child another identity (`SpawnHeader::uid`, `gid`). The only way to become root is `/bin/login` (also `sudo`, `passwd`, `useradd`, `userdel`): `init` starts an image whose SHA-256 matches the `login` built with this system as uid 0, with the caller's uid as real uid (ADR-23).

## Requests to init

Handle protocol (`docs/ipc/handle.md`), `control` sub-codes in `abi::init`: `EXEC_BUFFER` (fresh memory at `EXEC` for a program's image), `SCRATCH` (fresh memory at `SCRATCH`, replacing and freeing the previous; 0 bytes frees it), `SPAWN` (from that image; a `SpawnHeader` and the new `ARGS` strings in the session page; `focus` gives it the console), `WAIT` (deferred until the process ends; the exit code, or `KILLED` after a fault), `KILL`, `EXIT`, `GROW`, `GETPID`, `PS` (`abi::ProcInfo` records in the session page), `MEMINFO` (`abi::MemInfo`), `INTERRUPT` (from `ui` on Ctrl+C: ends the foreground program unless it is the leader), `GETUID` (`abi::ids`: uid, gid, real uid), `SVC_LIST` (`abi::ServiceInfo` records), `SVC_RESTART` (root only), `USB_CONNECT` (root only, a handle to `usb` at `CAP_USB` and a session at `SHM_USB`, ADR-49). `KILL` works on the caller's own processes, or any for root. For servers only: `MAP_PCI` (a PCI BAR into the caller's `MMIO` window; "BAR 6": the function's configuration page), `PCI_IRQ` (the handler of a PCIe INTx line into `CAP_IRQ`; a line shared by several drivers signals `init`, which signals each, ADR-24), `DMA_ALLOC` (up to 2 MiB of contiguous RAM at `DMA`, its physical address in the reply); from `devices`: `DEVICES_READY` (it has started: `ui` gets a handle to it), `POWER_BUTTON` (`init` signals `fs`, which syncs the disk and powers off); from `fs`: `LEADER_IMAGE` (the image in its `EXEC` buffer is `/bin/login`, checked against its built-in digest; `init` keeps a copy) `SERVICES` (the text of `/etc/services`) and `NET_IMAGE` (`/sbin/net`, checked against its digest). `init` keeps the last 64 exit codes nobody waited for yet. `init` never calls a server; servers call `init` (`ui` for `INTERRUPT`, `devices` for `POWER_BUTTON`, drivers at start), which cannot form a cycle.

## Server crashes (service manager)

`init`'s service manager (`servers/init/src/services.rs`, the built-in `services.conf`) starts `ui`, `devices`, `fs` and `login` again when they end: at once for the first crash, then after 100, 400, 1600 ms; the 5th crash within a minute stops the service and logs it. A logout is not a crash: `login` starts again at once. The backoff timer is `devices`: `init` writes the deadline in `DevPage::init_deadline` and signals it; `devices` signals `init`'s own notification (bound to `init`'s thread, so the wake-up arrives on its endpoint). IRQ handler caps are created once, owned by `init`, and bound to each new instance; IRQControl and the SMC cap move back from `devices` before it is freed, and the kernel's shared timer is cancelled.

A new instance gets the old one's place: every running program gets a handle to the new server, and its existing session frames are shared with it (`ui`: console sessions; `devices`: handles only; `fs`: file sessions). Requests queued on the dead endpoint are re-sent by the kernel to the new one. Calls the server was handling or had deferred would wait forever (without MCS the reply caps die with the server): every server publishes them (`abi::Waiting` in `UiPage`, `DevPage`, `FsPage`, maintained by `crates/server`), and `init` rewrites those clients' registers so their calls return `Closed`. When a program ends, `init` sets its bit in `FsPage::ended` and signals `fs`, which closes that client's handles before another process can reuse the index.

`init`'s own stack is 128 KiB with no guard page; the process table lives on its heap (an overflow silently overwrote `init`'s console state).

## Ownership and cleanup

- Each process slot in `init` has its own allocator owner (2..255), with a pool of 16 MiB for programs and 2 MiB for system servers. Every object of the process (VSpace, page tables, frames, CNode, TCB, own endpoint) and every cap copy made for it (`alloc_copy`) is charged to that owner, so `free_owner` frees all of it: no per-cap bookkeeping and no RAII wrappers.
- Session regions are frames owned by the client, mapped into the server through cap copies also owned by the client: when the client ends, they vanish from the server too.
- Processes can never take the last `SYSTEM_RESERVE` = 8 MiB of RAM (kept for system servers).
- Deleting the TCB stops the thread; deleting the VSpace returns its ASID.
- 8-bit ASIDs (ADR-17): at most 254 processes besides `init` (251 with `ui`, `devices` and `fs` running). `spawn` then returns `TooManyProcesses`.

## Priorities (ADR-14)

`init` 255, `ui` 200, `devices` 190, `fs` and `net` 185 (equal: they share a PCIe line on VirtualBox, ADR-24), focused program 60 (`Priority::Focus`, also gets the console's input), background program 50. Equal priorities are time-sliced by the kernel (2 ms tick).

## Programs

Programs are files in `/bin` (ADR-22): `core` (coreutils and `edit`), `demo`, `bench`, the shell, and `#!` stubs (ADR-11). The caller's `libos` reads the image into its `EXEC` buffer and `init` builds the process from it. `init` embeds only `ui`, `devices` and `fs`, plus, in test builds, `apps/demo` for the self-tests that run before the disk is mounted. `fs` hands `init` the image of `/bin/login` after mounting; `init` starts it (the console's leader) and starts it again whenever it ends. `login` starts the user's shell. Each process gets its own copy of the image pages; sharing read-only pages between processes is possible later if RAM requires it.

`init` tells `ui` and `fs` when a process ends (bits in `UiPage::ended` and `FsPage::ended`): `ui` drops its raw mode and pending read, `fs` closes its handles and the tokens it shared, so a process reusing the index starts clean.
