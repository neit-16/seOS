# ADR-50: passive servers

**Status:** Accepted.

## Context

- **ADR-47's addendum:** on MCS, seL4's fastpath takes a `Call` only to a server without a scheduling context (SC) of its own, and a `ReplyRecv` only when the caller has none either (`src/fastpath/fastpath.c`). Every seOS server has its own SC, so every request takes the slowpath: `read_0_ns` 252 → 337 ns (release kernel).
- **Criteria**: `read_0_ns` ≤ 260 ns; a client killed in the middle of a request leaves no server stopped; every test and fuzz passes.
- **What the kernel does** (read in `../seL4`, the pinned version):
  - A `Call` to a server without an SC lends it the caller's SC; the reply gives it back.
  - A notification may have an SC bound. A thread without an SC that is woken through its bound notification borrows it (`maybeDonateSchedContext`) and gives it back when it waits on its endpoint again (`maybeReturnSchedContext`).
  - Deleting an SC unbinds it from whatever thread holds it (`schedContext_unbindAllTCBs`). A server running on a client's SC when the client's memory is freed is left with none: runnable, never scheduled.
  - `SchedContext_UnbindObject(sc, tcb)` works only if `tcb` holds `sc`; `SchedContext_Bind(sc, tcb)` needs `sc` lent to no thread and `tcb` without an SC, whatever notification `sc` is bound to.

## Decision

### Which servers are passive
- **`ui`, `fs`, `net`, `usb`:** the servers programs call. Their own SC stays bound to their notification: interrupts, doorbells, alarms and `init`'s signals run on it, with the service's `cpu` budget (ADR-47). Requests run on the caller's SC.
- **A program that serves** (`server::run_passive`; today only demo's `ipc-server`, which `read_0_ns` measures): `init` gives it a notification of its own for its SC to rest on.
- **`devices` stays active:** it is the clock (its timer thread), and the passive servers call it (`ALARM`, `SLEEP`). A call to an active server lends nothing, so no SC is ever two servers deep.
- **`blk`, `nic` stay as they are:** no IPC clients, only doorbells.

### Becoming passive
- A server starts with its SC bound, as now, and sets itself up. Before its first wait it calls `init` (`init::PASSIVE`); `init` binds the server's SC to the server's notification as well (`SchedContext_Bind`; the kernel allows an SC bound to a thread and a notification at once).
- When the thread next waits on its endpoint with no signal pending, the kernel takes the SC off it (`maybeReturnSchedContext`): passive from then on, and never while it runs. Each signal lends the SC again until the next wait.
- **Rejected on the way:** `init` unbinding the SC from the thread, after a `seL4_NBSendRecv` that was to make the server wait first. A signal already pending (`ui` nearly always has log records) makes that wait return at once: `init` then took the SC from a running server, which stopped for good, and the boot with it.

### Nothing waits inside a server
- A server that keeps a caller waiting (a deferred reply) runs on that caller's SC until it answers: every other request meanwhile takes the slowpath, and answering takes the SC away in the middle of the server's loop.
- `ipc::Status::Pending` (new): "not yet; ask again when your ready notification (ADR-30) is signalled". `libos::Handle::call` waits for that notification and sends the same request again; programs never see it. The notification is not cleared first, so a signal sent right after the `Pending` reply is not lost; an older one costs one more round.
- Each passive server keeps, per client, the one call that waits (programs ask one thing at a time): its request (op, handle, offset, length), its state, and its result once done, which goes to the same request asked again. Another request from that client gives it up; an ended client's goes.
  - `fs`: a pipe read or write with nothing to move arms the handle (the `poll` machinery) and answers `Pending`; the retry does the work.
  - `net`: connect, read, write, accept, recv, resolve, ping, trace, capture and filter waits; `pump` finishes them, and a call done during its own request is answered at once.
  - `ui`: a terminal read, a window's events, the mouse, the desktop's next request, the login screen's question.
  - `usb`: a transfer (with its timeout).
- `devices`, active, keeps its deferred `SLEEP` replies: they lend it nothing.

### Rescue
- Before `init` frees an ending program, it tries `SchedContext_UnbindObject(its SC, server)` on each passive server. That succeeds only on the server running on it, if any; `init` then binds that server's own SC to its thread (`SchedContext_Bind`: the SC is lent to no one, the server runs on another). The server finishes the request (its reply reaches no one), waits again, and the kernel gives the SC back to its notification: passive again.
- A server crashing while it runs on a caller's SC: `init` ends it as before; the reply objects it held answer their callers `Closed` (ADR-47).
- Tested: a client killed 100 ms into a 300 ms request of a passive server (process self-test `rescue`).

## Consequences
- Requests take the fastpath: `read_0_ns` 244–263 ns (336–344 before; criterion 260).
- A request's CPU time is charged to the caller's budget, not the server's; a service's `cpu` cap now limits only the work its notification wakes it for.
- A call that waits costs one more round trip (the retry); calls that do not wait cost nothing more.
- `init` grows (passive conversion, rescue); `init_ram_bytes` budget 3 MiB.
