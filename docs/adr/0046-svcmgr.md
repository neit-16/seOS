# ADR-46: `svcmgr`, the service manager outside the root task

**Status:** Accepted.

## Context

- **, point 3:** the root task keeps mechanism only, while policy runs in processes that can start again.
- **Before this, two managers:**
  - `init` held the system services' restart policy: the backoff, 5 crashes in a minute, and logout against crash.
  - `svcd`, started by `login`, ran the daemons, and nothing watched it.

## Decision

### `init`: mechanism

- **What `init` still does:**
  - starts the system services at boot, in order, with their caps and memory budget (`services.conf`, built in);
  - starts one again when `svcmgr` asks (`init::SVC_SET`, with `SVC_START`);
  - records what `svcmgr` says of one that is down (`SVC_LATER`, `SVC_STOPPED`), for `svc list`.
- **What cannot wait for `svcmgr`:**
  - `devices` is started again at once: it is the clock `svcmgr`'s delays are measured with.
  - The console's `login` is started again at once while there is no `svcmgr`.
  - `svcmgr` itself is started again a second after it ends.
- **Where `svcmgr` comes from:**
  - `fs` hands its image to `init` after `login`'s (`init::SVCMGR_IMAGE`).
  - `init` checks that it is the one built with the system (SHA-256 and length, as for `login` and `net`), and keeps it, to start it again.
- **Parenthood:**
  - `init` makes `svcmgr` the **parent** of every system service. `svcmgr`'s `WAIT` (`ANY_CHILD`) therefore learns when one ends, with its exit code, as it learns of its daemons: no new event mechanism.
  - When `svcmgr` ends, its children (services and daemons) keep running. The next `svcmgr` becomes their parent.
  - `svc restart` detaches the service from `svcmgr` before ending it: a restart asked for is not a crash.
  - The console is never handed back to `svcmgr` (`login`'s parent).
- **The table's order:** `svcmgr` comes before the network cards, so that `svc list`'s positions stay the table's (cards not found are left out of the list).

### `svcmgr`: policy

- **System services:** what `init` decided before, now here.
  - `login` ending without being killed is a logout: it starts again at once.
  - `restart = never` in `/etc/services`, or the 5th crash in a minute: stopped (`SVC_STOPPED`).
  - Otherwise it starts again after 0, 0.1, 0.4, 1.6 or 3.2 s (`SVC_LATER`, then `SVC_START`).
- **Daemons:** as `svcd` did; `svcd` is gone.
- **Taking over:**
  - `svcmgr` writes the daemons it runs to `/tmp/svcmgr.state`.
  - A new `svcmgr` adopts those still running, checked against `ps` (the pid runs the daemon's program).
  - It starts again the system services that ended while there was no `svcmgr`.
- **A service it did not know yet:** `net` starts again later, when `fs` sends its image. A child that ends under a pid `svcmgr` does not know is matched to the service `init` now shows down; `init` shows `net` as starting meanwhile, not down.

### What stays in `init`

`PS` and `MEMINFO` read `init`'s own tables. They report state; they are not policy. Moving them would make `svcmgr` a server everyone calls, for about 40 lines.

## Consequences

- **Tests:**
  - `kill svcmgr`: `init` starts it again; the new one takes over `httpd`, and starts it again when it is killed.
  - The service tests (`fscrash`, `svc restart` of `fs`, `devices`, `ui`, `net`, `nic0`) and the daemon tests run through `svcmgr`.
- **`root_task_loc`:**
  - 4,262 lines before, 4,332 after (the earlier counting).
  - The policy moved out was small (about 40 lines), and supervising `svcmgr` costs more. `init` has mechanism only now, but it is not smaller.
  - The 2,500 of needs the drivers' code out of `init` (PCI, DMA, framebuffer: earlier–36).
- **The backoff blocks `svcmgr`:** one service's 3.2 s delay holds the others' restarts meanwhile (marked `shortcut:` in the code).
