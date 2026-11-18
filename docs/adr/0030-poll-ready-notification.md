# ADR-30: `poll`: one ready notification per program, signalled by the servers

**Status:** Accepted.

## Context
A program could wait for one thing at a time: a `read` on a socket, a pipe or the console blocks the whole program. `nc`, chat, proxies and `ssh` need to wait for several things at once: a socket, the keyboard and a timeout. Programs have one thread (P1), and servers answer requests with deferred replies.

## Decision
- **The ready notification:** `init` gives each program a notification at `CAP_READY` when it starts it.
- **Signal caps in the servers:**
  - Each server (`ui`, `devices`, `fs`, `net`) gets a send cap to that notification at slot `READY_FIRST + client index` of its CNode. The badge is the server's bit (`poll::FROM_*`).
  - Servers' CNodes grow to 2^9 slots (`SERVER_CNODE_BITS`); programs' stay at 2^6, so the cost per program is unchanged.
- **`ARM` (`poll::ARM`, the same code 32 on `net`, `fs` and `ui`'s stdin):**
  - The server answers with what the handle is ready for now (`READ`, `WRITE`, `HUP`).
  - If it is ready for nothing, the server remembers the request once. When the handle becomes ready, it calls `server::ready(client)`, which is a `seL4_Signal` on that slot.
- **Timeout:** `devices::READY_AT` (µs) signals the program's notification at the deadline.
- **`libos::poll(&mut [PollFd], timeout)` runs in rounds:**
  1. `seL4_Poll` the notification, which clears old signals;
  2. `ARM` every handle;
  3. if one is ready, return;
  4. otherwise ask for the timeout (once) and `seL4_Wait`, then start the next round.

  An extra signal only costs one more round, because every round asks the servers again. A signal can never be lost: the notification keeps its bits until the program waits.
- **When a server restarts:** `init` mints the caps again into the new server's CNode, and signals every program (`FROM_INIT`) so that it arms its handles again; the old server forgot them.
- **When a program ends:** `init` revokes the untyped its objects came from, which removes every copy of its cap from the servers. No cleanup is needed in the servers.
- **Non-blocking sockets** (`opt::NONBLOCK`): a call that would wait answers `WouldBlock` at once. `connect` still blocks, with its timeout.

## Rejected alternatives
- **Wake-ups routed through `init`:** one more IPC per event, and `init` is the most critical process.
- **The program passes its cap on each `ARM` (cap transfer):** leaves the IPC fastpath, and a slot to manage per call.
- **Threads in programs:** against P1 (one thread per program, no locks).
- **Every CNode at 2^9 slots:** each program would cost 14 KiB more, over the 256 KiB budget for a minimal process.

## Consequences
- `poll` works over sockets, pipes, files (always ready) and stdin (the console when the program has the focus, or a pipe).
- Measured on QEMU (`bench`): a packet to `poll` returning in 33 µs (budget 100 µs).
- Each server CNode costs 16 KiB more (4 servers).
- `devices`' timer table grows from 32 to 128 entries.
- A program can arm at most one interest per handle; re-arming replaces it.
- Not covered: GUI windows (`ui`'s events for desktop programs), which have their own call (`next_event`).
