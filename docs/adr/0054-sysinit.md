# ADR-54: `sysinit`: the servers' start and their devices out of the root task

**Status:** Accepted.

## Context

- **, point 3:** the root task keeps mechanism only (boot, resource allocation, process creation, fault handling); policy moves to restartable processes; `root_task_loc` ≤ 2,500, a gate. It was 5,221 at the end of earlier (gate missed; it was reported only).
- **Where the lines were** (same rule as `root_task_loc`): server bring-up and wiring about 1,500; process lifecycle 600; PCI, DMA and display 480; the `control` dispatch 470; memory, exec and code ops 370; ELF loading 270; dmaguard windows 240; service supervision 250; the rest (types, console, DTB, heap, allocator glue) about 1,050. No dead code; test-only code already behind `selftest`.

## Decision

### What `sysinit` does
- **Starts the servers and drivers**, in their order: `dmaguard`, `ui`, `devices`, `blk`, `usb`, `fs`, then `net` and the cards once `fs` has sent `/sbin/net`; starts them again when `init` says so (`EVENT_START`).
- **Holds their devices:** it reads the devices from a copy of the device tree; it holds the ECAM pages, the INTx lines and their sharing (ADR-24), the IRQ handlers' copies, device frames, DMA regions (`DMA_ALLOC`), the framebuffer (`FRAMEBUFFER`), the kept regions (the disk region, each card's region).
- **Holds `dmaguard`'s windows** (ADR-51): the table, the reports, `DROP`; it ends a driver `dmaguard` refused, and the guarded drivers when `dmaguard` ends.
- **Cleans up after a driver ends:** its window dropped, bus mastering and INTx off, its DMA memory freed; a virtio-mmio card reset.
- **Wires servers to each other:** `blk`↔`fs`, `nic`↔`net`, `usb`→`ui`, `devices`' alarms for `fs`, `net`, `usb`.
- **Answers drivers:** `MAP_PCI`, `PCI_IRQ`, `DMA_ALLOC`, `FRAMEBUFFER` (`CAP_SYSINIT` in every server it makes).

### What `init` keeps
- Boot, the allocator, ELF loading, creating processes and threads (`devices`' timer thread too), scheduling contexts, `SPAWN`, `exec`, the signed-code check (W^X, ADR-42).
- Faults, ending processes, `WAIT`, `KILL`, rescuing passive servers (ADR-50), `PS`, `MEMINFO`, memory ops, `SURFACE`.
- **Every session:** the servers' consoles, their handles to `devices`, `net`'s session with `fs`, every program's sessions, and joining them again when a server starts again; `DEVICES_READY`, `POWER_BUTTON`, `USB_CONNECT`.
- **Its own links with each server:** the pages it shares (`UiPage`, `DevPage`, `FsPage`, `NetPage`, `HidPage`, the log ring) and its send caps to their notifications.
- The service table, `svcmgr`, `login`, and the restart rules (what restarts at once).

### How a server is made
1. `sysinit` asks `SERVER_NEW` (kind, arguments in its session page). `init` builds it from the image it holds, binds its notification, gives it a console, its sessions and `init`'s links, and copies its CNode, VSpace, TCB, endpoint and notification to `sysinit`'s slots `child(index)`. The server waits.
2. `sysinit` fills in the rest with objects it asks `init` for, each charged to the server it is for or to `sysinit` (`OBJ_NEW` frames, `OBJ_DEVICE`, `OBJ_PIECE` contiguous frames, `OBJ_IRQ`, `OBJ_PT` page tables, `OBJ_FAULT`). seL4 copies no unmapped page-table cap, so page tables are mapped by `init` (`OBJ_PT`).
3. `SERVER_RUN`: `init` starts it and joins programs' sessions with it. If step 2 fails, `SERVER_DROP`: freed, not a crash.

### `sysinit`'s CSpace and memory
- One CNode of 2^15 slots with a guard to 64 bits (a root task's shape), so `crates/caps` (`init`'s allocator glue and mapping, shared) works on its CNode.
- It owns no untyped memory: `res::Remote` asks `init`. What it keeps past a server's life (window contents, DMA memory, the framebuffer, kept regions, ECAM) is charged to `sysinit`, and freed by `OBJ_FREE` with `init`'s handle. So a driver that ends takes nothing away from `dmaguard` before its window is dropped (the order `init` kept before: window first, then free).

### Events (`SysPage`)
- `init` writes events to a ring and signals `sysinit`: `ENDED` (a server it made ended, after `init` freed it), `START` (start a kind again), `NET_IMAGE`, and in test builds `DMA_TEST`/`DMA_CHECK` (`dmatest`).
- `init` never calls `sysinit`; `sysinit` calls `init`. No call cycle.
- Two askers (an `init` rule and `svcmgr`) may ask the same start: `sysinit` ignores a start of a running server, and refuses more than 10 starts of one kind in 10 s.

### Restart order after a `dmaguard` crash
- A server is wired to its peers (notification caps both ways) before `SERVER_RUN`.
- A driver taking an INTx line no driver is busy with unmasks it: a shared line that fired while all its drivers were gone stayed masked (found by `chaos-one dmaguard`).
- `sysinit` ends each guarded driver (`ui` last) and handles the resulting events at once: the new `dmaguard` starts, then each driver, while `ui` still runs. A server that needs a console is not made while `ui` is down (as before); `svcmgr` tries again.

## Security, said plainly
- **The TCB does not shrink.** `sysinit` maps device memory and programs DMA through `dmaguard`; compromised, so is the system.
- **What improves:** the root task no longer reads the device tree's devices, PCI configuration space or BARs, nor calls any server (it called `dmaguard`, a passive server, to drop a window). A bug there crashes a process, not the root task. `init`'s IPC surface loses `MAP_PCI`, `PCI_IRQ`, `DMA_ALLOC`, `FRAMEBUFFER`.

## Consequences
- `root_task_loc`: 5,221 → about 3,900; gate 4,000. The plan's 2,500 needs more out of the root task: the service table (about −350, next) and then core mechanism (sessions, exec), which the maintainer did not want before v0.4.0.
- Eleven system processes; `sysinit` about 1,900 lines; RAM and size budgets measured and reported.
- **Limits (shortcuts):**
  - `sysinit` is not restarted if it ends: its servers run on, nothing restarts them; restarting it needs its state kept.
  - A storming shared INTx line makes `sysinit` give up its budget before acknowledging (MCS `yield`), instead of `init`'s 1 ms timer.
