# The handle protocol

earlier, ADR-9. Code: `crates/ipc` (encoding, host-tested and fuzzed), `crates/server` (the server side), `crates/libos` (the client side).

## Model

- A **handle** is an open resource: a console stream now, later a file, pipe, socket or window.
- On the client side a handle is an **endpoint cap with its own badge** (ADR-6). The server learns the client and the handle from the badge, which the kernel sets; it never trusts identity written in the message.
- Badge layout: `uid << 32 | client << 16 | handle` (16 bits each; bit 62 marks faults, bit 63 notifications). `client` is the client's process index, which also selects its session region; `uid` is the caller's user id, set by `init` (ADR-23).
- Every client has, per server, **one fixed shared memory region** (its session). `read`/`write` name an offset and a length in that region; data never travels in the IPC buffer.

## Requests

A request is the IPC label plus three words, so it always fits the four fast message registers and takes the kernel fastpath (ADR-13). A compile-time assert in `crates/ipc` keeps it that way.

| Label | Operation | Word 1 | Word 2 | Word 3 | Reply value |
|---|---|---|---|---|---|
| 1 | `read` | 0 | offset | length | bytes placed in the region |
| 2 | `write` | 0 | offset | length | bytes taken (server-defined) |
| 3 | `stat` | 0 | offset | length | bytes of metadata written |
| 4 | `control` | sub-code | argument | argument | server-defined |
| 5 | `close` | 0 | 0 | 0 | — |
| 6 | `open` | resource selector | offset | length | the new handle |

A reply is a status in the label plus one value. Status codes: `0 Ok`, `1 BadRequest`, `2 BadHandle`, `3 NotPermitted`, `4 NotFound`, `5 WouldBlock`, `6 Closed`, `7 TooLarge`, `8 NoMemory`, for files `9 Exists`, `10 NotDir`, `11 IsDir`, `12 NotEmpty`, `13 NoSpace`, for the network `14 TimedOut`, `15 Refused`, then `16 Loop` (ADR-41), `17 Stalled` (a USB endpoint) and `18 Pending` (ADR-50: not yet; the server signals the caller's ready notification when it may ask the same request again; `libos::Handle::call` waits and asks again, so programs never see it). An unknown label or out-of-range offset gets an error reply; servers never panic on input.

A request may be answered later (a console read waits for a line, `sleep` for time): the server saves the caller's reply cap and the caller simply stays blocked in `seL4_Call`.

Each server documents only its `open` and its `control` sub-codes. The server loop answers with `seL4_ReplyRecv` (reply and wait in one system call) and allocates nothing per request.

## Waiting for several handles (ADR-30)

`net`, `fs` and `ui` (stdin) take `control` `poll::ARM` (32) on a handle: the reply is what it is ready for now (`READ` 1, `WRITE` 2, `HUP` 4); if nothing, the server signals the caller's ready notification (`CAP_READY`) once when something is. `devices::READY_AT` signals it at a deadline. `libos::poll` arms every handle, waits on the notification, and asks again.

## Services

| Server | Handle (client cap slot) | Operations |
|---|---|---|
| `init` | process services (`CAP_INIT`) | `control`: `SPAWN` (arguments in the session page), `WAIT` (deferred until the process ends; `ANY_CHILD`: until any child ends, its PID), `KILL`, `EXIT`, `GROW` (heap), `GETPID`, `PS`, `MEMINFO`, `PROGRAMS`, `INTERRUPT` |
| `ui` | stdin (`CAP_STDIN`), stdout, stderr | `write` on stdout/stderr: printed at once (lines never mix); `read` on stdin: one line, only for the foreground program; `control` `RAW` on stdin: every byte as typed, no echo (the shell) |
| `devices` | time, power, PCI (`CAP_DEVICES`) | `control`: `SLEEP` (microseconds, deferred), `WALL_CLOCK` (seconds since the epoch), `SET_WALL_CLOCK` (µs since the epoch and its source; system processes and root), `CLOCK_SOURCE` (`rtc`, `ntp` or by hand), `READY_AT` (µs: signals the caller's `CAP_READY`, `poll`'s timeout), `SHUTDOWN`, `REBOOT`, `PCI_COUNT`, `PCI_INFO` (bus 0), `ALARM` (signals `fs`) |
| `fs` | files (`CAP_FS`) | `open` (path in the session region) returns a handle number in the client's table; `read`, `write`, `stat`, `close` on it; `control`: `SEEK`, `TRUNCATE`, `SYNC`, `MKDIR`, `RMDIR`, `UNLINK`, `RENAME`, `STATFS`, `STAT_PATH`. Details: `docs/ipc/fs.md` |

Sub-code values are in `crates/abi`. The page layout and cap slots are in `docs/architecture/process-layout.md`.

## Speed (Apple M1, QEMU + HVF, median of 20)

| Measurement | Value | Budget |
|---|---|---|
| `read` of 0 bytes, program to server and back | 243 ns | 2 µs |
| `read` of 64 KiB through the session region | 2.86 µs | 20 µs |
