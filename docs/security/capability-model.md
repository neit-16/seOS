# Capability model

Who holds which capability, and why. Slot numbers are in `crates/abi`; how `init` builds each process is in `docs/architecture/process-layout.md`.

## Principles

- A program gets **endpoints to the servers it may use** and nothing else: no device frames, no IRQ handlers, no untyped memory, no IRQControl. It asks `init` for memory (`GROW`) and processes (`SPAWN`).
- **Identity is in the badge** the kernel delivers with each call (ADR-6): client index and uid (ADR-23). Servers never trust identity written in a message.
- **Every object is charged to its process's owner** in `init`'s allocator; ending the process frees everything it had (`docs/architecture/resource.md`).
- **W^X**: no page is both writable and executable; pages without execute right are mapped `ExecuteNever`.

## Who holds what

| Holder | Capabilities | Why |
|---|---|---|
| `init` (root task) | All untyped memory, IRQControl, `SchedControl`, the SMC cap (while `devices` is not running), the original of every server's reply objects (ADR-47), every IRQ handler (created once at boot), its own notification, the pages it shares with `ui`, `devices`, `fs`, the log ring | It builds and frees every process (ADR-2, ADR-3) and restarts the services, so it must keep what a new instance needs |
| Program (any user) | `CAP_INIT` (badge: its index), stdin/stdout/stderr to `ui`, `CAP_DEVICES`, `CAP_FS`, `CAP_NET` (badges: index + uid), its own endpoint `CAP_SERVE`, `CAP_CONNECT` if started with a connection; root only, after `USB_CONNECT`: `CAP_USB` and its session | Process services, console, time and randomness, files, sockets, USB pipes |
| `ui` | The PL011's frame, the UART IRQ handler, its notification, the `UiPage` (log ring, foreground, raw modes, owed calls), each client's console session; `CAP_DEVICES` (once `devices` is up); the `HidPage` (shared with `usb`) instead of the xHCI controller | Console, keyboard and pointer input from `usb` (ADR-49) |
| `devices` | RTC and GPIO frames, the GPIO IRQ handler, PCIe bus 0 configuration space (`ECAM`), a virtio-rng's BARs and 32 KiB of DMA memory when the machine has one, the **SMC cap** (moved, not copied), its timer thread's TCB and scheduling context and a copy of **SchedControl** (ADR-47: to arm that thread), send caps to `fs`'s and `init`'s notifications, the `DevPage` | Time, its timer thread (MCS, ADR-47), power off/reset (PSCI, patch 6), the power button, PCI discovery, the service manager's timer |
| `blk` (ADR-48) | `CAP_DEVICES`, the NVMe controller's BAR frames (`MAP_PCI`), its INTx IRQ handler (`PCI_IRQ`), the disk region (2 MiB of DMA memory, 512 KiB headless) and the `BlkPage`, both `init`'s and shared with `fs`, a send cap to `fs`'s notification | Disk driver |
| `usb` (ADR-49) | `CAP_DEVICES`, the xHCI controller's BAR frames (`MAP_PCI`), its INTx IRQ handler (`PCI_IRQ`), 512 KiB of DMA memory, the `HidPage` (`init`'s, shared with `ui`), a send cap to `ui`'s notification, the session of each program connected through `USB_CONNECT` | USB host driver: keyboards and pointers for `ui`, USB pipes |
| `fs` | `CAP_DEVICES`, the disk region and the `BlkPage` (shared with `blk`), a send cap to `blk`'s notification, the `FsPage`, the log ring | File system, pipes, system log |
| `net` (image checked like `login`'s) | `CAP_DEVICES`, `CAP_FS` (reads `/etc/network`), the network card's configuration page and BARs (`MAP_PCI`), its INTx line (`PCI_IRQ`, shared with the disk on VirtualBox), 2 MiB of DMA memory (1 MiB headless), the `NetPage` | Network driver and TCP/IP (ADR-24) |
| `login` (privileged image) | The same caps as any program; runs as uid 0 | The only way to change identity (ADR-23) |

`devices` gives IRQControl and the SMC cap back to `init` before it is freed, so a new `devices` can get them.

USB pipes (ADR-49) are for root's programs only: `init` refuses `USB_CONNECT` for any other uid, and `usb` checks the uid in the badge again on every request. HID devices are listed but refused to pipes (`NotPermitted`): their input is `ui`'s.

## What a program cannot do

`sectest` (in `/bin/bench`, run by `bob` in the demo) checks each of these; each must be refused.

| Attempt | What stops it |
|---|---|
| Act as root, start a program as root | uid comes from `init`; only uid 0 may choose another (`SPAWN`) |
| Read another user's private file, `/etc/users`; write `/bin`; `chmod`/`chown` someone else's file | `fs` checks permissions with the uid from the badge |
| Use other clients' handle numbers, guess handle tokens | Handles are per client (badge); tokens are random 64-bit values from `devices` |
| Kill `login` or a system server | `KILL` only for the caller's own processes (or root) |
| Power off, restart a service | `devices` and `init` refuse callers whose uid is not 0 |
| Listen on a port below 1024 | `net` refuses callers whose uid is not 0 |
| Read the UART's or the disk's registers | No mapping: the access faults and `init` kills the program |
| Execute a data page | `ExecuteNever`: instruction fetch fault, killed |

## Trusted parts

- The seL4 kernel, with the six patches listed in ADR-17 and ADR-20.
- `init` (all memory, all processes).
- **Drivers that use DMA (`blk` with NVMe, `nic` with virtio-net, `usb` with xHCI).** Without an IOMMU (VirtualBox ARM offers none) a device can read and write any physical memory, so the driver that programs it can too. Capability isolation does not cover device DMA. See `known-limits.md`.
- `fs` for file permissions, `login` for passwords.
