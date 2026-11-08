# Process layout and the init contract. Constants live in `crates/abi` (shared by `init` and `crates/rt`); the process manager is `servers/init/src/process.rs`.

## Address space

| Virtual address | Contents | Rights |
|---|---|---|
| ELF segments (link address, `0x20_0000` today) | Program image, copied page by page from the ELF | From the segment flags: `R`, `RX` or `RW`. A page that would be both writable and executable is refused (`SpawnError::WriteExecute`) |
| `0x10_0000_0000` (`HEAP_BASE`) upward | Heap, grown by `GROW` requests, at most 1 GiB | `RW` |
| `0x7f_000f_0000`..`0x7f_0010_0000` | Stack, 64 KiB; `sp` starts at `STACK_TOP` = `0x7f_0010_0000` | `RW` |
| `0x7f_000e_f000` | Guard page: never mapped, a stack overflow faults | — |
| `0x7f_0011_0000` (`IPC_BUFFER`) | seL4 IPC buffer | `RW` |
| `0x7f_0012_0000` (`ARGS`) | Arguments: the program name, then each argument, each NUL-terminated; length in `x0` at entry | `R` |

All pages without `X` are mapped `ExecuteNever` (W^X enforced by the CPU). Stack, IPC buffer and arguments share one last-level page table, so a process needs 6 page tables plus its root VSpace. Everything is mapped at `spawn`: no demand paging (ADR-12).

## Caps

Each process has its own CNode of 16 slots (`CNODE_BITS = 4`):

| Slot | Cap |
|---|---|
| 1 (`CAP_INIT`) | Endpoint to `init`, badged with the PID, rights Write + GrantReply. Also the thread's fault endpoint, so `init` gets requests and faults on one endpoint and knows the sender from the badge |
| 2..15 (`CAP_HANDLES`) | Caps passed by `spawn(.., handles)`, copied from `init`'s CSpace |

## Requests to init (earlier handle protocol)

| Label | Arguments | Reply |
|---|---|---|
| `EXIT` (0x100) | MR0 = exit code | none: `init` frees the process |
| `GROW` (0x101) | MR0 = bytes | MR0 = start of the new memory, 0 = out of memory (all or nothing) |
| `PAUSE` (0x102) | — | never (tests) |

Any other label is a seL4 fault message: `init` logs PID, program, fault kind, address and pc, then frees the process.

## Ownership and cleanup

- Each process slot in `init` has its own allocator owner (2..255), with a pool of `PROCESS_LIMIT` = 16 MiB. Every object of the process (VSpace, page tables, frames, CNode, TCB) is allocated to that owner, so `free_owner` frees all of it: no per-cap bookkeeping and no RAII wrappers.
- Processes can never take the last `SYSTEM_RESERVE` = 8 MiB of RAM (kept for system servers).
- Deleting the TCB stops the thread; deleting the VSpace returns its ASID.
- 8-bit ASIDs (ADR-17): at most 254 processes besides `init`. `spawn` then returns `TooManyProcesses`.

## Priorities (ADR-14)

`init` 255, focused app 60 (`Priority::Focus`), background app 50 (`Priority::Background`); `Processes::set_priority` switches between the two. Equal priorities are time-sliced by the kernel.

## Programs

earlier has no file system: `init` embeds one multi-call binary (`apps/demo`, ADR-11) and the program name picks the command (`hello`, `counter`, `spin`, `crash`, `hog`, plus test programs). Each process gets its own copy of the image pages; sharing read-only pages between processes is possible later if RAM requires it.
