# Developing seOS

For people who change the OS itself: the kernel configuration, `init`, the servers and the drivers. Programs that run on seOS are in `docs/app-dev/`. Setup, the `cargo xtask` commands and the source layout are at the end of this page.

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
4. `cargo xtask vbox-test target/dist/os-<version>/os-<version>.ova`: imports the OVA and runs the release demo script on it (required before every release; there is no macOS ARM CI runner with VirtualBox).
5. Tag the commit `v<version>`.

The OVA's VM settings are in `ovf_descriptor` in `xtask/src/main.rs`; its UEFI variables (boot timeout 0) in `support/vbox/seOS.nvram.gz` (`support/vbox/README.md`).

## Setup

The target is aarch64: VirtualBox 7.2+ on Apple silicon, and QEMU `virt` for development (ADR-7). On a Mac with [Homebrew](https://brew.sh):

```sh
brew bundle            # every host tool, from Brewfile (VirtualBox asks for your password)
cargo xtask setup      # checks the tools, fetches pinned seL4 sources, creates .venv
cargo xtask run        # build kernel + init, boot on QEMU: a window shows the screen, the terminal is the serial console (quit with Ctrl-A then X)
```

If `cargo` is not found after `brew bundle` (Homebrew's rustup is keg-only), add it to your shell once:
`echo 'export PATH="$(brew --prefix rustup)/bin:$PATH"' >> ~/.zprofile`, then open a new terminal.
`rust-toolchain.toml` pins the nightly; rustup fetches it on the first `cargo` command.

On Linux (Debian/Ubuntu), install instead: rustup, `gcc-aarch64-linux-gnu cmake ninja-build python3-venv device-tree-compiler mtools e2fsprogs qemu-system-arm`, then run the same two `cargo xtask` commands.

`cargo xtask vbox-test` builds the UEFI disk, boots it in VirtualBox and runs the boot test and the demo over the VM's serial port (TCP `127.0.0.1:6001`; while `cargo xtask run --platform vbox` runs, `nc 127.0.0.1 6001` is its console).

## Commands

`--platform qemu|qemu-efi|vbox` selects the kernel's device tree (default `qemu`, ADR-16). `qemu-efi` is QEMU booted the VirtualBox way: QEMU's edk2 firmware runs the EFI elfloader from the GPT disk `target/qemu-efi/disk.img`.

| Command | What it does |
|---|---|
| `cargo xtask setup` | Check host tools (prints the install command for each missing one), fetch pinned sources, create `.venv` |
| `cargo xtask build [--platform P] [--release]` | Build kernel, `init` and the elfloader boot image |
| `cargo xtask run [--platform P] [--release] [--fresh]` | QEMU: boot with HVF/KVM if available, else TCG (`qemu-efi`: rebuild its disk, boot through UEFI), the screen (`ramfb`) in a window, the serial console in the terminal. Its disk, `target/qemu/my-disk.img`, is kept between runs and untouched by the tests; `--fresh` makes a new one (after changing a program). VirtualBox: rebuild the tests' VM disk and start the VM window (nothing kept: use `vbox-mine`) |
| `cargo xtask test [--verbose]` | Automated QEMU tests (self-test build, fresh disk): boot, drive the shell through the demo (files included), reboot, shutdown, check the disk on the host (`e2fsck`, `debugfs`), power button, panic, UEFI boot from the disk. The USB tablet gets absolute motion through QMP. The screen is compared with `tests/screens/qemu-*.ppm.gz` (QMP `screendump`; `SEOS_BLESS=1` writes new references, to check by eye) |
| `cargo xtask check` | `fmt --check`, `clippy -D warnings`, unit tests (Definition of Done) |
| `cargo xtask budget [--save]` | Measure resource and simplicity budgets on QEMU, compare with `budget.json` |
| `cargo xtask bench [runs] [--save]` | Timings (valid only with HVF/KVM): boot, spawn, IPC; writes `target/bench.json`, `--save` makes it the baseline `bench.json` |
| `cargo xtask fuzz <target> [secs] [seed]` | Fuzz on QEMU: `init`, `devices`, `fs`, `net`, `ui` with random requests; `wasm`: broken modules to `/bin/wasm`'s loader. Prints `FUZZ <target>: PASS` |
| `cargo xtask wasi-test` | The headless build on QEMU: SIMD and large modules, the official `wasi-testsuite` and real applications (SQLite, QuickJS, ripgrep, built from their sources into `target/wasm-apps`) over SSH (ADR-40). `WASI_ONLY=<part>` runs only the tests whose name holds it, with their output |
| `cargo xtask wasi-vendor <clone>` | Copies the prebuilt Preview 1 tests of a `wasi-testsuite` clone (branch `prod/testsuite-base`) into `tests/wasi-testsuite`, without their custom sections |
| `cargo xtask licenses` | Every dependency's license, and the vendored test suite's, must allow seOS's license (MIT OR Apache-2.0) |
| `cargo xtask stress [secs]` | Stress run with every fuzz target, memory before and after |
| `cargo xtask repeat <n> '<command line>'` | One QEMU boot, the command run n times as root, failures and DNS notes counted (rare failures) |
| `cargo xtask image [--platform qemu-efi] [--release] [--disk-mib N]` | VirtualBox boot disk `target/vbox/disk.img` (or QEMU's, `target/qemu-efi/disk.img`): GPT with an EFI system partition (`\EFI\BOOT\BOOTAA64.EFI`) and the ext2 system partition (ADR-21) |
| `cargo xtask disk [--disk-mib N]` | A fresh disk for `run`, `target/qemu/my-disk.img`, with `/bin` and `/etc` (what was saved on the old one goes) |
| `cargo xtask vbox-mine [--fresh]` | Your own VirtualBox VM, `seOS (mine)`: made once from the release OVA, then only started, so what you save stays (the tests' VM `seOS` gets a new disk on every test). `--fresh`: a new one from a new release. Do not run it during `vbox-test`: both forward the same ports |
| `cargo xtask m1 [--platform P]` | The text-mode demo script (`docs/demo/m1-script.md`), two boots |
| `cargo xtask vbox-create` | Create the VirtualBox VM `seOS` with the supported devices |
| `cargo xtask vbox-test` | The same demo, shutdown and power button tests on the VirtualBox VM (headless, serial over TCP). The pointer is driven, and the screen read (`tests/screens/vbox-*.ppm.gz`), through VirtualBox's bundled Python API (`IMouse`, `IDisplay`) |
| `cargo xtask clean` | Remove `target/` |

Every boot by `test`, `vbox-test`, `budget` and `bench` keeps its full console log, pass or fail, in `logs/<date-time>-<command>/` (not removed by `clean`).

## Layout

```
kernel/config.cmake    seL4 kernel options (the only place they are set)
kernel/CMakeLists.txt  boot image project: kernel + elfloader (ADR-15)
kernel/vbox-arm.dts    VirtualBox's device tree plus a chosen node (ADR-16)
kernel/patches         seL4 patches for VirtualBox and Hypervisor.framework (ADR-17)
servers/init           root task: resources, process manager, init services
servers/ui             console server (PL011, stdin/stdout/stderr)
servers/devices        time, power and PCI server (sleep, wall clock, shutdown, reboot, power button, lspci)
servers/fs             files: block cache, ext2 at /, RAM files at /tmp (docs/ipc/fs.md)
servers/blk            the disk's driver (NVMe), a process of its own (ADR-48, docs/ipc/blk.md)
servers/usb            the USB host (xHCI): keyboards and pointers for ui, USB pipes for root's programs (ADR-49, docs/ipc/usb.md)
drivers/pl011          UART driver (used by ui)
drivers/nvme           NVMe driver (used by blk)
drivers/xhci           xHCI USB host driver (used by usb)
drivers/usb-hid        USB keyboard and pointer reports (used by usb; ui uses its pointer type)
apps/shell             the shell (docs/user-guide/shell.md)
apps/coreutils         /bin/core: ls, cat, grep, ... and the editor (docs/user-guide/coreutils.md)
apps/sample            a sample program installed by copying it into /bin
apps/bench             measurement programs (fsbench, pipebench, ...)
apps/demo              sample programs (one multi-call binary); the self-tests run it from init
crates/abi             init <-> process contract (layout, caps, control codes)
crates/ipc             handle protocol (host-tested, fuzzed)
crates/cmdline         shell line editor, VT100 key decoder, word splitting, paths (host-tested)
crates/ext2            ext2 file system (host-tested against mke2fs/e2fsck)
crates/libos           runtime and API for every program
crates/server          server event loop
crates/usertimer       one-shot timers on MCS: devices' timer thread (ADR-47)
crates/elf             ELF loader (host-tested)
crates/resource        kernel object and CSlot allocator (host-tested)
support/targets        Rust target spec aarch64-sel4-roottask (from rust-sel4)
xtask                  build/test/measure tool
docs/adr  docs/architecture  docs/ipc  docs/security  docs/user-guide  docs/deps.md  docs/perf
```
