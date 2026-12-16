# ADR-14: Fixed priorities

**Status:** Proposed.

## Context
Keyboard, mouse and screen must respond immediately.

## Decision
Order: `init` > `ui` > `devices` > `fs` > `net` > focused app > background apps.

## Rejected alternatives
A custom scheduler, MCS.

## Consequences
`ui` tells `init` which app has focus.

## Effect on simplicity, resources and speed
Responsive without scheduler code.

## Amendment(0.7.0): `devices` and `svcmgr` above `ui`

- **Found:** the release checks' `stress` run. A program sending requests to `ui` without pause (`fuzz ui 60`, as an ordinary user) made the machine reset after 45 s.
- **Why:** `ui` is passive (ADR-50). A caller runs it on the caller's own scheduling context at `ui`'s priority, 200. `devices` (190) and `svcmgr` (a program) were below it and starved. The software watchdog (ADR-61) was not fed, and it reset the machine.
- **Decision:**
  - The order is now `init` > `devices`, `svcmgr` (201) > `ui` (200) > `fs`, `net` > programs.
  - `devices`' work is short: the time, timers, random numbers. Keys and the screen stay as quick.
  - `svcmgr`'s daemons run as programs, not at its priority.
- **Not fixed:** while a program floods `ui`, programs below it, such as the shell and `sshd`, get little CPU. They recover when it stops (known limits).
- **Rejected for now:** capping every program's CPU (9.8 ms every 10 ms). It fixed the reset, but one login hung in about 15 boots during the checks, and the cause was not found.
