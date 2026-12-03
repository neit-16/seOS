# ADR-54: `sysinit`: the system's bring-up and device policy out of the root task

**Status:** Proposed. maintainer approved the split and an eleventh system process .

## Context

- **, point 3:** the root task keeps mechanism only (boot, resource allocation, process creation, fault handling); policy moves to restartable processes. `root_task_loc` ≤ 2,500, a gate. It was 5,221 at the end of earlier (gate missed; reported only).
- **Where the lines are** (earlier count, same rule as `root_task_loc`): server bring-up and wiring 1,485; process lifecycle 605; PCI, DMA and display 480; the `control` dispatch 468; memory, exec and code ops 368; ELF loading 270; dmaguard windows 243; service supervision, login and `svcmgr` 245; the rest (types, console, DTB, heap, allocator glue) about 1,050. Dead code: none. Test-only code: already behind `selftest`.
- So the target needs the bring-up, the device resources and the service policy out of `init`. Deleting is not enough.

## Decision

### `sysinit`, a server `init` starts first and restarts
- **Takes:**
  - starting the servers and drivers, in their order: `dmaguard`, `ui`, `devices`, `blk`, `usb`, `fs`, then `net` and the cards;
  - the device tree's devices, PCIe (ECAM, BARs, INTx lines and their fan-out), DMA regions, the framebuffer;
  - `dmaguard`'s windows and reports;
  - cleaning up after a driver ends (bus mastering off, windows dropped, regions freed);
  - the service table, `/etc/services`, the `SVC_*` calls, and the images and digests of `login`, `svcmgr` and `net`.
- **`init` keeps:**
  - boot, the allocator, ELF loading, creating processes, `SPAWN` and `exec`;
  - the signed-code check: whoever maps code checks it (W^X, ADR-42);
  - faults, ending, `WAIT`, `KILL`, rescuing passive servers;
  - memory (`GROW`, `SHRINK`, `SCRATCH`), `PS`, `MEMINFO`, `SURFACE`;
  - the console, the log ring, and the programs' sessions with the servers.

### How `sysinit` builds a server
- **Its CSpace looks like a root task's:** one CNode of 2^15 slots with a guard to 64 bits, its own CNode, VSpace and TCB caps at the initial slots, `IRQControl`, a copy of `SchedControl`. So it runs `init`'s allocator (`crates/resource`) and mapping code against its own CNode.
- **Its memory:** untyped memory `init` gives it at start: every device region, and a RAM pool. Objects it makes for a server (pages, notifications, IRQ handlers, DMA regions) are its own, accounted per server inside its allocator.
- **Creating a server is still `init`'s:** `sysinit` asks `SERVER_NEW` with the image in its exec buffer, the kind, priority and CPU share. `init` loads the ELF, makes the TCB, scheduling context, endpoint, bound notification and reply objects, keeps the endpoint for programs' sessions, and copies the server's CNode, VSpace and notification into slots of `sysinit`'s. The server waits. `sysinit` fills its CNode and VSpace, then `SERVER_RUN`.
- **`init` is told** what it needs to serve programs: the servers' pages it shares with programs, through `SERVER_NEW`'s reply and calls `sysinit` makes.

### Restart
- `init` starts `sysinit` again at once if it ends, as it does `devices`.
- What `sysinit` must find again: the servers it started and their objects. They stay alive while `sysinit` is down: its untyped pool, the objects made from it and their caps live in its CNode, which `init` keeps and hands to the next `sysinit`. A state page in the same CNode holds the service table's counters.

### Security, said plainly
- **The TCB does not shrink.** `sysinit` can map device memory and program DMA: if it is compromised, so is the system. This is relocation.
- **What does improve:** the root task no longer parses the device tree's devices, PCI config space, `/etc/services` or image digests; a bug there crashes a process that restarts, not the root task. The root task no longer calls any server (today it calls `dmaguard`, a passive server, to drop a window). Its IPC surface loses about 15 operations.

## Consequences

- Eleven system processes (ADR-51 had ten). RAM and size budgets change by what is measured; the maintainer is told.
- The server ELFs move from `init`'s image into `sysinit`'s.
- `docs/security/tcb.md` lists `sysinit` with `init`.
