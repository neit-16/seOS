# Process layout and the init contract

earlier, extended (sessions, servers), earlier (`fs`, driver services) and earlier (programs from the disk, environment, standard streams). Constants live in `crates/abi` (shared by `init` and `crates/rt`); the process manager is `servers/init/src/process.rs`.

## Address space

| Virtual address | Contents | Rights |
|---|---|---|
| ELF segments (link address, `0x20_0000` today) | Program image, copied page by page from the ELF | From the segment flags: `R`, `RX` or `RW`. A page that would be both writable and executable is refused (`SpawnError::WriteExecute`) |
| `0x20_0000_0000` (`SHM_INIT`) | Session with `init`: 4 KiB (`spawn` arguments) | `RW` |
| `0x20_0001_0000` (`SHM_UI`) | Session with `ui`: 16 KiB (console data) | `RW` |
| `0x20_0002_0000` (`SHM_CONNECT`) | Session with the server given to `spawn(.., connect)`: 64 KiB | `RW` |
| `0x20_0003_0000` (`SHM_FS`) | Session with `fs`: 64 KiB (paths, file data, directory records) | `RW` |
| `0x30_0000_0000` (`SESSIONS`) | Servers only: client `i`'s session region at `SESSIONS + i * 64 KiB` | `RW` |
| `0x40_0000_0000`… | Servers only: `ui`'s page shared with `init` (`UI_PAGE`), device registers (`UART`, `RTC`, `GPIO`), `devices`' view of PCIe bus 0 (`ECAM`, 1 MiB), `fs`'s page shared with `init` (`FS_PAGE`) | `RW` / device |
| `0x50_0000_0000` (`DMA`) | Servers only: 2 MiB of physically contiguous RAM from `DMA_ALLOC` (`fs`: NVMe queues and the block cache) | `RW` |
| `0x51_0000_0000` (`MMIO`) | Servers only: PCI device registers from `MAP_PCI`, one BAR after another | device |
| `0x10_0000_0000` (`HEAP_BASE`) upward | Heap, grown by `GROW` requests, at most 1 GiB | `RW` |
| `0x7f_000f_0000`..`0x7f_0010_0000` | Stack, 64 KiB; `sp` starts at `STACK_TOP` = `0x7f_0010_0000` | `RW` |
| `0x7f_000e_f000` | Guard page: never mapped, a stack overflow faults | — |
| `0x7f_0011_0000` (`IPC_BUFFER`) | seL4 IPC buffer | `RW` |
| `0x7f_0012_0000` (`ARGS`) | NUL-terminated strings, length in `x0` at entry, in three sections separated by a string holding only byte `0x1e`: the arguments (the name typed first), the environment (`KEY=VALUE`), the settings (`cwd=/path`; `stdin=`, `stdout=`, `stderr=` each `console` or `fs:<token>`, ADR-22). Missing sections: no environment, `/`, the console | `R` |
| `0x58_0000_0000` (`EXEC`) | The image of a program this process is starting (`EXEC_BUFFER`), freed by `SPAWN`; at most 4 MiB | `RW` |

All pages without `X` are mapped `ExecuteNever` (W^X enforced by the CPU). Stack, IPC buffer and arguments share one last-level page table, so a process needs 6 page tables plus its root VSpace. Everything is mapped at `spawn`: no demand paging (ADR-12).

## Caps

Each process has its own CNode of 64 slots (`CNODE_BITS = 6`):

| Slot | Cap |
|---|---|
| 1 `CAP_INIT` | Handle to `init` (process services), badge = process index |
| 2 `CAP_FAULT` | `init`'s endpoint with `FAULT_BADGE` set: the thread's fault endpoint, so `init` tells faults from requests |
| 3, 4, 5 | stdin, stdout, stderr: handles to `ui` (handles 0, 1, 2) |
| 6 `CAP_DEVICES` | Handle to `devices` (time) |
| 7 `CAP_SERVE` | The process's own endpoint: every process can be a server; clients connected to it send here |
| 8 `CAP_CONNECT` | Handle to the server given to `spawn(.., connect)` |
| 9 `CAP_FS` | Handle to `fs` (files, docs/ipc/fs.md) |
| 16-21 | Servers only: IRQ handler (`ui`: UART; `devices`: GPIO power button; `fs`: the NVMe disk's INTx line), `IRQControl` (`devices`), send cap to the bound notification (`devices` for timer wake-ups; `fs` waits on it for disk completions), own CNode (to save reply caps), SMC cap (`devices`, PSCI power off/reset, ADR-20), send cap to `fs`'s notification (`devices`, for `ALARM`) |
| 32-63 | Servers only: saved reply caps of deferred requests |

Servers have a notification bound to their thread; IRQs, timer wake-ups and `init`'s log signal arrive on the same wait as requests, with `NOTIFY_BADGE` set.

## Requests to init

Handle protocol (`docs/ipc/handle.md`), `control` sub-codes in `abi::init`: `EXEC_BUFFER` (fresh memory at `EXEC` for a program's image), `SPAWN` (from that image; a `SpawnHeader` and the new `ARGS` strings in the session page; `focus` gives it the console), `WAIT` (deferred until the process ends; the exit code, or `KILLED` after a fault), `KILL`, `EXIT`, `GROW`, `GETPID`, `PS` (`abi::ProcInfo` records in the session page), `MEMINFO` (`abi::MemInfo`), `INTERRUPT` (from `ui` on Ctrl+C: ends the foreground program unless it is the shell). For servers only: `MAP_PCI` (a PCI BAR into the caller's `MMIO` window), `PCI_IRQ` (the handler of a PCIe INTx line into `CAP_IRQ`; one holder per line), `DMA_ALLOC` (2 MiB of contiguous RAM at `DMA`, its physical address in the reply); from `devices`: `POWER_BUTTON` (`init` signals `fs`, which syncs the disk and powers off); from `fs`: `SHELL_IMAGE` (the image in its `EXEC` buffer is `/bin/shell`; `init` keeps a copy). `init` keeps the last 64 exit codes nobody waited for yet. `init` never calls a server; servers call `init` (`ui` for `INTERRUPT`, `devices` for `POWER_BUTTON`, drivers at start), which cannot form a cycle.

## Server crashes

`init` starts `fs` again when it ends (at most 5 times), gives every running program a handle to the new `fs` and shares their existing session frames with it. Requests queued on the dead endpoint are re-sent by the kernel to the new one. The request `fs` was handling when it died would wait forever (without MCS the reply cap dies with the server): `fs` keeps that client in `FsPage::current`, and `init` rewrites the client's registers so the call returns `Closed`. When a program ends, `init` sets its bit in `FsPage::ended` and signals `fs`, which closes that client's handles before another process can reuse the index.

`init`'s own stack is 128 KiB with no guard page; the process table lives on its heap (an overflow silently overwrote `init`'s console state).

## Ownership and cleanup

- Each process slot in `init` has its own allocator owner (2..255), with a pool of 16 MiB for programs and 2 MiB for system servers. Every object of the process (VSpace, page tables, frames, CNode, TCB, own endpoint) and every cap copy made for it (`alloc_copy`) is charged to that owner, so `free_owner` frees all of it: no per-cap bookkeeping and no RAII wrappers.
- Session regions are frames owned by the client, mapped into the server through cap copies also owned by the client: when the client ends, they vanish from the server too.
- Processes can never take the last `SYSTEM_RESERVE` = 8 MiB of RAM (kept for system servers).
- Deleting the TCB stops the thread; deleting the VSpace returns its ASID.
- 8-bit ASIDs (ADR-17): at most 254 processes besides `init` (251 with `ui`, `devices` and `fs` running). `spawn` then returns `TooManyProcesses`.

## Priorities (ADR-14)

`init` 255, `ui` 200, `devices` 190, focused program 60 (`Priority::Focus`, also gets the console's input), background program 50. Equal priorities are time-sliced by the kernel (2 ms tick).

## Programs

Programs are files in `/bin` (ADR-22): `core` (coreutils and `edit`), `demo`, `bench`, the shell, and `#!` stubs (ADR-11). The caller's `libos` reads the image into its `EXEC` buffer and `init` builds the process from it. `init` embeds only `ui`, `devices` and `fs`, plus, in test builds, `apps/demo` for the self-tests that run before the disk is mounted. `fs` hands `init` the shell's image after mounting; `init` starts the shell and starts it again whenever it ends. Each process gets its own copy of the image pages; sharing read-only pages between processes is possible later if RAM requires it.

`init` tells `ui` and `fs` when a process ends (bits in `UiPage::ended` and `FsPage::ended`): `ui` drops its raw mode and pending read, `fs` closes its handles and the tokens it shared, so a process reusing the index starts clean.
