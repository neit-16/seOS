# Developing seOS

For people who change the OS itself: the kernel configuration, `init`, the servers and the drivers. Programs that run on seOS are in `docs/app-dev/`. Setup and the `cargo xtask` commands are in the top-level `README.md`.

## Architecture in one page

seL4 runs in the kernel; everything else is in user space and written in Rust (ADR-1, ADR-4).

| Process | Source | Does |
|---|---|---|
| `init` (root task) | `servers/init` | Gets all memory and devices from seL4 at boot, starts the services, creates and ends every process, checks memory budgets, restarts crashed services, handles faults (ADR-2, ADR-23) |
| `ui` | `servers/ui` | The console (serial PL011 and the screen), keyboard and pointer input from `usb`, terminals, the login screen, the desktop and its windows (ADR-25, ADR-26) |
| `usb` | `servers/usb` | The xHCI controller, USB keyboards and tablets (their input goes to `ui`), USB pipes for root's programs (ADR-49, `docs/ipc/usb.md`) |
| `devices` | `servers/devices` | Time (timer, RTC), random numbers, PCI configuration, the power button, shutdown and reboot (ADR-20) |
| `fs` | `servers/fs` | The NVMe disk, the ext2 file system, pipes, permissions (ADR-21, ADR-22) |
| `net` | `servers/net` (`/sbin/net`) | virtio-net and TCP/IP (smoltcp): DHCP, DNS, TCP, UDP, ping (ADR-24) |

These, with `blk`, `nic` and `svcmgr`, are the system processes (ADR-3, ADR-49); `login` is the first program `init` starts from the disk. `servers/init/services.conf` lists the services, their order, memory budget and the capabilities each gets.

### Capabilities and identity

A process holds only the capabilities `init` gave it (`docs/security/capability-model.md`): endpoints to the servers it may call, its own memory, and nothing else. A server knows who calls from the endpoint's **badge**, which `init` mints with the process number, the user and the terminal (ADR-6). There is no ambient authority: a program that has no capability to a device cannot reach it, whatever its user.

### IPC

One request is a `seL4_Call` with a label and three words, so it stays on the kernel's fast path (ADR-13); bulk data goes through a shared page per client and server (`docs/architecture/process-layout.md`). The label is an `Op` (`crates/ipc`): Read, Write, Stat, Control, Close, Open; Control's first word is a server-specific code (`crates/abi`). Each server is single-threaded and replies in order, or later for requests that wait (ADR-10). Protocols: `docs/ipc/`.

### Memory

No paging (ADR-12). `init` charges every page, including page tables and kernel objects, to a process's budget; a process over budget gets `NoMemory` (`docs/architecture/resource.md`).

## Devices

| Device | VirtualBox 7.2 ARM | QEMU `virt` | Driver |
|---|---|---|---|
| CPU timer, GICv3 | yes | yes | seL4 |
| PL011 serial | port 1 on (off in the OVA, see below) | yes | `drivers/pl011` in `ui` |
| PL031 RTC | yes | yes | `devices` |
| PL061 GPIO (power button) | yes | yes | `devices` |
| PCIe (ECAM) | yes | yes | `devices` |
| NVMe | yes | yes | `drivers/nvme` in `fs` |
| virtio-net (PCI) | yes | yes | `drivers/virtio-net` in `net` |
| xHCI, USB keyboard and tablet | yes | yes | `drivers/xhci`, `drivers/usb-hid` in `usb` |
| ramfb via fw_cfg | `QemuRamFB` | `-device ramfb` | `drivers/fw-cfg`, `drivers/ramfb` in `ui` |

Device addresses and interrupts come from the device tree built into the kernel (`kernel/vbox-arm.dts` or the one QEMU dumps; ADR-16). VirtualBox removes the PL011 when its serial port is off and moves the RTC, the GPIO and the PCIe interrupts down one place; `init` finds out at start by probing the PL011's ID registers (`servers/init/src/console.rs`, `dtb.rs`; ADR-27).

## Adding a driver

1. A `no_std` crate in `drivers/` with the register code only, and unit tests that run on the host where possible.
2. Choose the server that owns the device (one owner per device; most new devices are PCI and belong to a new or an existing server).
3. In `init`: give that server the device's capabilities (`services.conf` `caps`, and the code that maps them in `servers/init/src/process.rs`). PCI devices go through `MAP_PCI`, `PCI_IRQ` and `DMA_ALLOC`, which `init` allows only to the server named for the device.
4. Test on QEMU first, then on VirtualBox (`cargo xtask vbox-test`): VirtualBox's devices differ in details (interrupt sharing, reset timing).

## Adding a server

A server is a process with an endpoint (`CAP_SERVE`) and a loop over `crates/server` (`Ctx`, `Reply`). Add it to `services.conf`, give clients a badged capability to it from `init`, document the protocol in `docs/ipc/`, and write an ADR. Each new system process counts against the budget of 5 (README section 2); prefer adding to an existing one.

## Testing

| Command | When |
|---|---|
| `cargo xtask check` | Every change: format, clippy, host unit tests |
| `cargo xtask test` | Every change: the demo on QEMU (self-test build), screens compared with `tests/screens/` |
| `cargo xtask vbox-test` | Every change to a driver, the boot or `init`: the same on the VirtualBox dev VM |
| `cargo xtask budget` | Resource and simplicity budgets (`budget.json`) |
| `cargo xtask bench` | Speed budgets (needs HVF: a Mac; the M1 numbers are the reference, `docs/perf/reference-machine.md`) |
| `cargo xtask stress [fuzz-seconds]` | Stress, fuzz of the five servers, `-m 128M` text mode |

Every run keeps its console log in `logs/<date-time>-<command>/`, pass or fail. Run long tests under `caffeinate -i` so the Mac does not sleep. A test that fails on timing: check the host's load first.

## Releasing

1. `cargo xtask check`, `test`, `vbox-test`, `budget`, `bench`, `stress`: all pass.
2. Set `VERSION` in `xtask/src/main.rs`, update `CHANGELOG.md` and `RELEASE_NOTES.md`.
3. `cargo xtask release`: builds the release image (kernel printing off, optimised), the disk (reproducible: the same commit gives the same disk), and `target/dist/os-<version>/` with the OVA, the notes, `THIRD_PARTY_LICENSES.md` and `SHA256SUMS`. VirtualBox is not needed for this step.
4. `cargo xtask vbox-test target/dist/os-<version>/os-<version>.ova`: imports the OVA and runs the first release script on it (required before every release; there is no macOS ARM CI runner with VirtualBox).
5. Tag the commit `v<version>`.

The OVA's VM settings are in `ovf_descriptor` in `xtask/src/main.rs`; its UEFI variables (boot timeout 0) in `support/vbox/seOS.nvram.gz` (`support/vbox/README.md`).
