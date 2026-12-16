# ADR-20: Power off and reset through PSCI over HVC; power button on the PL061

**Status:** Accepted.

## Context
`shutdown` and `reboot` must really power off or reset the machine: QEMU exits or restarts, the VirtualBox VM goes to *Powered Off* or resets. VirtualBox's *ACPI Shutdown* (on ARM VMs, a power button wired to a GPIO) and QEMU's `system_powerdown` must do the same.

On both targets the firmware interface is PSCI. User code at EL0 cannot call it. seL4 17.0.0 has `KernelAllowSMCCalls`: an SMC cap whose holder may ask the kernel to issue `smc #0` with chosen registers. Spike results (Apple M1, QEMU 11.1.1 + HVF, VirtualBox 7.2.22):

| Call | QEMU + HVF | VirtualBox ARM |
|---|---|---|
| DTB `psci` method | `hvc` | `hvc` |
| `smc #0` from EL1 (unpatched seL4) | kernel hangs | not tested |
| `hvc #0` from EL1, `PSCI_VERSION` | `0x10001` (PSCI 1.1) | `0x10002` (PSCI 1.2) |
| `hvc #0`, `SYSTEM_OFF` / `SYSTEM_RESET` | QEMU exits / restarts | VM Powered Off / resets |

The power button is pin 3 of a PL061 GPIO on both, named by the DTB's `gpio-keys/poweroff` node. VirtualBox's PL061 (`DevPL061.cpp`) implements only both-edge and level interrupts; single-edge is a to-do in its source, so a rising-edge interrupt never fires there.

## Decision
- **Patch 6, option `KernelArmSMCConduitHVC`:** the kernel's SMC call issues `hvc #0`. Three lines in `smc.c` plus the option, default OFF.
- **Only `devices` holds the SMC cap** (`CAP_SMC`), moved there by `init` with `IRQControl`. `devices` exposes `SHUTDOWN` and `REBOOT` controls and calls PSCI `SYSTEM_OFF` (`0x84000008`) or `SYSTEM_RESET` (`0x84000009`). Any program may ask (the shell does); there is no user model.
- **Power button:** `init` reads the pin from the DTB and passes `power=<pin>` to `devices`, which maps the PL061, sets the pin as an input with a **both-edge** interrupt and powers off on the first edge. QEMU's PL061 supports both edges too, so one setting works on both targets.
- Nothing is flushed before powering off: there is no file system yet. A later change adds the flush step to `devices`' power-off path.

## Rejected alternatives
- **VirtualBox VMMDev power-off request:** VirtualBox only, needs a PCI driver, and QEMU would still need PSCI.
- **A new kernel system call for PSCI:** larger than patch 6 and adds an object type; the existing SMC cap already gives authority checks.
- **Rising-edge interrupt with a VirtualBox DTS property** (like `os,imsc-inverted` for the PL011): VirtualBox cannot deliver single-edge interrupts at all, and both edges work everywhere.

## Consequences
- One more kernel patch to carry (six); it does not touch verified code paths of other configurations.
- A held SMC cap can make any SMC/HVC call (the kernel filters nothing). It stays with `devices` alone.
- A press and a release both interrupt; the first one powers off, so a release never matters.

## Effect on simplicity, resources and speed
About 85 lines in `devices`, three in the kernel. No new process, no driver for VirtualBox-only hardware. Power-off is immediate.
