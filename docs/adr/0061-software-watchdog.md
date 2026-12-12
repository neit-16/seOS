# ADR-61: A software watchdog on every machine

**Status:** Accepted.

## Context

- **VirtualBox has no watchdog device.** VirtualBox 7.2.22's ARM machines have GIC, PL011, PL031, PL061, PCIe, virtio-net, e1000, VGA, flash and VMMDev, and no watchdog. Its `--iommu` setting is accepted and ignored. A guest cannot add hardware, so on VirtualBox (and in the OVA) a hang of `init` stayed a hang (ADR-60).
- **What seL4 offers instead:** MCS scheduling contexts (ADR-47). A thread whose context has a short budget and a period runs once per period, whatever the threads below it do (ADR-45 §4).

## Decision

- **`init` makes a second thread in `devices`:**
  - priority 255, `init`'s own. At 252 it was starved by a spinning `init` in the first test: the hardware watchdog reset the machine after 58 s instead. At equal priority `init`'s 10 ms round-robin slice ends and the thread runs;
  - 200 µs of budget every second;
  - an IPC buffer of its own (`WATCHDOG_IPC`), because it resets the machine through the SMC cap.
  - `devices` starts it (`CAP_WATCHDOG_TCB`).
- **The thread:**
  - Each period it compares the counter with a deadline. Past it, it calls PSCI `SYSTEM_RESET`.
  - Otherwise it yields, which waits for the next replenishment.
- **The deadline:**
  - 4.5 minutes at start, before the hardware watchdog's 5, so the software one acts first.
  - Then 45 s after each feed, before the hardware one's minute.
  - Feeds are ADR-60's: `svcmgr`, after each answer from `init`. `devices` now accepts them on every machine, not only where there is hardware.
- **On QEMU both run.** The hardware one is the last resort, for a hung kernel or a dead watchdog thread.
- **Test builds:** `wdtest hw` stops the software thread first (`devices::WATCHDOG` with offset 1, honoured only when `devices` was started with `selftest`), so that the hardware one is tested too.

## What it catches, and what not

| Hang | Software (every machine) | Hardware (QEMU) |
|---|---|---|
| `init`, `svcmgr`, a service, a deadlock between them | Yes, after 45 s | Yes, after a minute |
| `devices`' main thread | Yes: the feeds stop | Yes |
| The kernel, or interrupts off | No | Yes |
| The watchdog thread itself (a fault ends `devices`, which `init` restarts) | — | Yes |

## Rejected alternatives

| Alternative | Why not |
|---|---|
| `devices`' timer thread | It wakes only when the main thread arms it; a hung main thread leaves it asleep |
| `init` resetting on its own panic | Catches only a panic `init` still reports; the watchdog catches it 45 s later anyway, and the panic stays on the console meanwhile |
| VirtualBox's guest heartbeat (VMMDev) | VirtualBox only logs a missed heartbeat; acting on it needs an agent on the host |
| A watchdog process of its own | The same thread, plus a process and its IPC; `devices` already holds the SMC cap |

## Consequences

- **VirtualBox and the OVA:** a hang of anything but the kernel now costs 45 s and a reboot.
- **On QEMU:** a hang resets after 45 s instead of a minute.
- **The root task grows** by the thread's creation (about 30 lines).
- **Each second, the watchdog thread preempts** whatever runs for a few microseconds.
