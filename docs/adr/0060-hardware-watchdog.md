# ADR-60: A hardware watchdog, fed by `svcmgr`

**Status:** Accepted.

## Context

- **Services and drivers recover today:** `init` and `svcmgr` restart them (ADR-46, `chaos`).
- **The lowest layers do not.** A kernel error halts and spins. An `init` panic reports and stops. A hang (a loop, a deadlock) stands until someone power-cycles the machine. An edge device has no one beside it.
- **A watchdog** is a hardware timer that resets the machine unless software restarts it in time.
- **The machines:**
  - QEMU offers an Intel 6300ESB on PCI (`i6300esb`) and an SBSA generic watchdog. The SBSA one is a system-bus device that the `virt` machine does not place.
  - VirtualBox ARM offers none that seOS knows of.

## Decision

- **The device:** QEMU's `i6300esb`, at PCI slot 8, with `-watchdog-action reset`. The long runs (`chaos`, `chaos-one`, `soak`, `timers`) use `pause` instead, so that their hang capture still sees the machine as it stopped.
- **The driver lives in `devices`,** which already owns the timer, power-off and reset.
  - At start: no first-stage interrupt, a 1 kHz clock, reboot enabled. Each of the two stages gets 150,000 ticks (about 2.5 minutes, so 5 minutes in all for the boot). Then the watchdog is enabled and **locked**: nobody can disable it again, a restarted `devices` included.
- **Feeding:**
  - `svcmgr` asks `devices` (`WATCHDOG`, system processes and root only) at the top of its loop, and waits for children for at most 5 s.
  - Each round therefore follows a call to `init` that `init` answered, even if only "timed out".
  - So the watchdog is fed only while the kernel, `init`, `devices` (its timer serves `init`'s timeouts) and `svcmgr` all run.
  - From the first feed on, each stage is 30,000 ticks: **one minute** without a feed resets the machine.
- **`sysinit`:** a function on its `NO_DMA` list (`8086:25ab`) is mapped read-write for its driver, without a `dmaguard` window. `sysinit` never gives it bus mastering or an SMMU entry, so it cannot take `devices`' virtio-rng window.

## Evidence

- **The watchdog test** (part of `test`):
  - `wdtest` (test builds, root) has `init` hang for good (`abi::init::HANG`).
  - `svcmgr`'s next call to `init` never returns, nobody feeds the watchdog, the machine resets and boots again to the login prompt: 70 s after the step began.
  - Found by it: QEMU's PL031 keeps its state across a reset, and `init`'s RTC self-test now acknowledges its IRQ first (release builds were not affected: `devices` already did).
- **The rest of the suite** runs for minutes with the watchdog at one minute: feeding works.

## Rejected alternatives

| Alternative | Why not |
|---|---|
| Feeding from `devices`' own timer | It proves only that `devices` runs: a hung `init` would go unnoticed |
| Feeding from `init` | `init` hanging is what the watchdog must catch; and the root task would grow |
| `init` resetting the machine on its own panic (PSCI) | Catches only a panic `init` still reports, not a hang; the watchdog catches both, a minute later |
| SBSA generic watchdog | Not placed by QEMU's `virt` machine |

## Consequences

- **A hang now costs at most a minute** (five during the boot), then a reset and a normal boot: services and data as after a power cut (the ext3 journal, ADR-52).
- **`svcmgr` must keep running.** It is restarted by `init` one second after it ends, well within the minute.
- **VirtualBox:** no watchdog; a hang there still needs someone to restart the VM (known limits).
- **Debugging:** a reset loses the hung machine's state. The long runs pause instead, and `init`'s black box survives only until the reset.
