# ADR-39: Dynamic memory, fair shares and limits for modules

**Status:** Accepted.

## Context
Now every program had a fixed 16 MiB pool, whatever the machine's RAM. A program of 50 MiB could not run on a 1 GB machine, and a 1 MiB program reserved nothing it did not use either way. The maintainer asked for allocation like Linux and Windows: a program takes what is free.

Linux and Windows hand memory out freely (overcommit, swap) and, when it runs out, kill a process (Linux's OOM killer) or slow down (swapping). An edge device managed only over SSH must never lose SSH that way.

Looking for what could still exhaust the system turned up three faults in what existed:
- `net` (64 sockets, 52 TCP buffers) and `fs` (256 open handles) shared their tables among all programs: one program could take them all, `sshd` included. Closed sockets kept their TCP buffer for up to 10 s, unattributed: opening and closing fast drained them too.
- `fs` kept shared tokens (`SHARE`) in an unbounded list: a program calling `SHARE` in a loop grew `fs`'s heap until `fs` failed for everyone.
- Every small `GROW` cost `init` one of its 16,384 CSlots. With no RAM limit, programs could use them all.

## Decision

### Memory is dynamic, with floors
- No per-program limit (`PROCESS_LIMIT` is gone): a program takes free RAM as it grows, in 2 MiB large pages past its first 2 MiB (one CSlot each, as).
- No overcommit, no swap, no OOM killer: memory is real and zeroed when it is given; a request that cannot be met fails at once (`OutOfMemory`) for the program asking.
- **One place decides:** `resource::Allocator::alloc` and `alloc_copy`, through which every allocation of `init` goes (frames, kernel objects, page tables, DMA, framebuffers). The scattered checks in `init` are gone.
- **What programs never take** (`reserved_ram`):
  - 8 MiB for `init` itself and what it builds;
  - plus, for each service, what its budget still allows it (`/etc/services`): a service can always reach its budget, whatever programs hold;
  - and the last 1,024 CSlots.
- **Shares** (`ipc::within_share`, the same rule for RAM and for the servers' tables), of what programs hold plus what is free beyond the reserve:
  - a program takes at most a quarter;
  - a user other than root at most half (root runs most programs on an edge device, so root has no user limit);
  - no program takes the last eighth: it stays for **daemons** (started by `svcd`: `sshd`, `httpd`, WebAssembly daemons) and services, which take at most half each.
- A daemon is marked by `init` in its badges (`ipc::BADGE_DAEMON`, bit 57) when a root process asks (`SpawnHeader::daemon`; `svcd` does). WebAssembly modules cannot start processes, so untrusted code cannot become a daemon. A root program could mark its children: root can end `sshd` anyway.

### The servers' tables follow the same rule
- `net`: sockets and TCP buffers per process, per user and for daemons. A closed socket's buffer counts for its process until it is freed. **Amended:** here a program takes at most **half**, not a quarter (`ipc::may_take_net`): a server's connections are its work, and with a quarter a web server on the headless build's 20 TCP buffers had 5, about 3 connections (`nettest` failed with `NoMemory`). Headless builds now have the desktop's 52 TCP buffers (ADR-34), so a program can hold 26.
- `fs`: open handles and shared tokens (a token counts for whoever made it until it is redeemed).

### Proven and tested
- `resource::admit`, the decision itself, is a pure function. Kani proves it for every input (`cargo xtask check`): an admitted request leaves the reserve free and stays within the share. Kani's first run found saturating sums that admitted requests near `u64::MAX`; the sums are checked now.
- Host tests: the reserve keeps services whole, programs never take the last CSlots, 20,000 random allocations and frees never break the reserve, grabbing programs never starve a daemon.
- On seOS (`cargo xtask test`): processes grab all the RAM, sockets, TCP buffers, open files and shared tokens they are given; meanwhile a new SSH session logs in, opens a file, runs a program and fetches over the network. Their memory all comes back.

### WebAssembly modules
- **Memory:** 16 MiB by default. The manifest (`memory_mib`, at most 1024) or `run --memory` asks for more; memory asked for by name is taken when the module starts, and a module that cannot have it does not start.
- **CPU:** `wasmi` fuel, in bursts: the module may run `fuel_millions` (default 100,000, about 30 s on the reference machine: 3,000 million took 1.0 s) million instructions between inputs or outputs; every I/O call (reading, writing, sockets, sleeping) starts a new burst. A server or a CLI tool runs for ever; a loop with no I/O, or one calling only clocks, is stopped (exit code 152, as Unix's SIGXCPU). `--fuel 0` or `fuel_millions = 0`: no limit.
- **Priority:** `/bin/wasm` lowers itself 10 steps below the other programs (`init::NICE`, only down), so a module that loops never takes the CPU from `sshd`, the shell or other programs. MCS budgets replace this.

## Rejected alternatives
- **Overcommit with an OOM killer (Linux):** the killed process may be `sshd`.
- **A larger fixed limit:** still wrong for small and large machines alike.
- **Reserve by user id (root):** on an edge device nearly everything runs as root; two root programs filled `fs`'s table and `sshd` could not read its keys (found by the test).
- **Swap:** no disk worth swapping to on an edge device, and the latency it brings.

## Consequences
- A program can use a quarter of the programs' RAM (about 230 MiB on a 1 GB machine), and a daemon half.
- Several misbehaving programs together can fill the programs' seven eighths: other programs then fail to start, but services and daemons, `sshd` included, keep their share. A shell already open can end them.
- Memory is not given back to `init` before a program exits (a SHRINK request with a threshold is the plan if long-running programs need it). *Done in `SHRINK` with 8 MiB of slack.*
- `alloc_32mib_ms` replaces the plan's `alloc_256mib_ms`: 256 MiB is more than a program's quarter of the test machines (QEMU 256 MiB, VirtualBox 1 GB).
- Heap pieces that get 4 KiB pages for want of a free 2 MiB block are counted (`MemInfo::small_fallbacks`; `free` and `soak` print it).
- `init`'s root CNode of 32,768 CSlots costs 1 MiB of kernel memory, 512 KiB more than before: `init_ram_bytes` is 2.33 MiB, and its budget is 2.5 MiB.
