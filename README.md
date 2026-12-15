# seOS — an operating system on seL4, written in Rust

seOS is a small, fortified operating system for ARM64 edge devices. It runs on the seL4 microkernel. Its own code is all Rust (`no_std` user space); the non-Rust parts that run are the seL4 kernel, the boot loader and the `ring` crate's cryptography. Applications are WebAssembly modules, and each one is protected twice:

- by the WebAssembly sandbox: it sees only its own memory and what it is given (directories, network ports, memory, CPU);
- by its own seL4 process, isolated by capabilities and the MMU.

## Try it

On a Mac with Apple silicon and VirtualBox 7.2 or later:
1. download `os-0.7.0.ova` from the release;
2. import it (**File → Import Appliance…**) and start it;
3. log in as `alice` with the password `alice`, then choose a new password.

Step by step, with troubleshooting: [`docs/user-guide/install.md`](docs/user-guide/install.md). To build seOS yourself: [First-time setup](#first-time-setup).

**What it runs on:**
- VirtualBox on Apple silicon (the OVA), and QEMU `virt` for development.
- No image for Windows, Linux on x86 or Intel Macs, and no real board yet: seOS is for virtual machines for now.
- One CPU: seOS does not use several cores.

## What it does today

- **Starts fast:** about 12 ms from the kernel's start to the shell's prompt (`cargo xtask bench`, QEMU). On VirtualBox, its firmware included, the login screen appears a few seconds after **Start**.
- **Uses little memory:** about 13 MB of RAM headless and 25 MB with the desktop (`cargo xtask budget`). The VM still has 1 GB, the least VirtualBox allows for ARM; the rest is free for programs.
- **Is managed over SSH** (with `scp` and SFTP).
- **Has a network stack:** TCP/IP (IPv4, IPv6), TLS, DNS and a firewall.
- **Runs WebAssembly modules on two engines**, with per-module permissions, also as daemons:
  - `wasmi`, an interpreter, runs a module as soon as it is copied in;
  - Wasmtime (`/bin/aot`) runs modules compiled ahead of time on a build machine and signed, 1.4 to 9 times faster than `wasmi`.
- **Release images trust no signing key.** On them `/bin/aot` runs nothing until you add your key to `/etc/aot-keys` ([`docs/user-guide/wasm.md`](docs/user-guide/wasm.md)). Until then three kinds of programs do not run:
  - compiled modules;
  - WASI 0.2 components;
  - modules that need exceptions (Lua, C++).
- **What the engines are checked against:**
  - all of WASI Preview 1, checked by the official `wasi-testsuite`, plus sockets;
  - WASI 0.2 components;
  - WebAssembly's own specification tests (`cargo xtask spec`);
  - real software as released, each output compared with Wasmtime's: SQLite, QuickJS, ripgrep, CPython, Lua, zstd, xz, brotli, C++ with exceptions, TinyGo (`cargo xtask workloads`).
- **Has a desktop** with a terminal, a file manager, an editor and the system's information. It gets no new features since the work goes into the headless, edge side.

Architecture decisions: [`docs/adr/`](docs/adr/). User guide: [`docs/user-guide/`](docs/user-guide/).

**Status: alpha.** seOS is under active development and its interfaces change between releases. It is meant for virtual machines, not yet for machines that matter.

**Demo accounts:** the image comes with `root`, `alice` and `bob`, whose passwords are their names.
- Each must choose a new password at its first login ([`docs/user-guide/accounts.md`](docs/user-guide/accounts.md)).
- The VM's forwarded ports (SSH 2222, web 8080 and 8443) listen on the Mac's `127.0.0.1` only, not on its network.

**Security:** who seOS defends against is in [`docs/security/threat-model.md`](docs/security/threat-model.md); what it does not protect against yet is listed in [`docs/security/known-limits.md`](docs/security/known-limits.md). To report a security problem, see [SECURITY.md](SECURITY.md). [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) applies to the project's spaces.

**Upgrading from 0.6.0:** install 0.7.0 anew; 0.6.0 cannot update itself ([`docs/user-guide/install.md`](docs/user-guide/install.md)).

**License:** MIT (the seL4 kernel inside the image stays GPL-2.0): see [LICENSING.md](LICENSING.md). Contributions: [CONTRIBUTING.md](CONTRIBUTING.md).

## First-time setup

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
| `cargo xtask licenses` | Every dependency's license, and the vendored test suite's, must allow seOS's MIT license |
| `cargo xtask stress [secs]` | Stress run with every fuzz target, memory before and after |
| `cargo xtask repeat <n> '<command line>'` | One QEMU boot, the command run n times as root, failures and DNS notes counted (rare failures) |
| `cargo xtask image [--platform qemu-efi] [--release] [--disk-mib N]` | VirtualBox boot disk `target/vbox/disk.img` (or QEMU's, `target/qemu-efi/disk.img`): GPT with an EFI system partition (`\EFI\BOOT\BOOTAA64.EFI`) and the ext2 system partition (ADR-21) |
| `cargo xtask disk [--disk-mib N]` | A fresh disk for `run`, `target/qemu/my-disk.img`, with `/bin` and `/etc` (what was saved on the old one goes) |
| `cargo xtask vbox-mine [--fresh]` | Your own VirtualBox VM, `seOS (mine)`: made once from the release OVA, then only started, so what you save stays (the tests' VM `seOS` gets a new disk on every test). `--fresh`: a new one from a new release. Do not run it during `vbox-test`: both forward the same ports |
| `cargo xtask m1 [--platform P]` | The M1 demo script (`docs/demo/m1-script.md`), two boots |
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
