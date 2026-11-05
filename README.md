# os — an operating system on seL4, written in Rust

Architecture decisions: [`docs/adr/`](docs/adr/).

## First-time setup

The target is aarch64: VirtualBox 7.2+ on Apple silicon, and QEMU `virt` for development (ADR-7).

| Tool | macOS (Apple silicon) | Ubuntu/Debian |
|---|---|---|
| rustup | https://rustup.rs | https://rustup.rs |
| aarch64 cross compiler | `brew install messense/macos-cross-toolchains/aarch64-unknown-linux-gnu` (gives `aarch64-linux-gnu-gcc`; `aarch64-elf-gcc` is a fallback, untested for the EFI image) | `apt install gcc-aarch64-linux-gnu` |
| cmake, ninja, python3, dtc | `brew install cmake ninja python dtc` | `apt install cmake ninja-build python3-venv device-tree-compiler` |
| GNU cpio (elfloader archive) | `brew install cpio` (xtask finds it) | built in |
| QEMU | `brew install qemu` | `apt install qemu-system-arm` |
| mtools (boot disk) | `brew install mtools` | `apt install mtools` |
| VirtualBox 7.2+ (ARM guests) | https://www.virtualbox.org | not needed |

You do not install the Rust toolchain by hand: `rust-toolchain.toml` pins the nightly and rustup fetches it.

```sh
cargo xtask run      # build kernel + init, boot on QEMU (quit with Ctrl-A then X)
cargo xtask vbox-test  # build the UEFI disk, boot it in VirtualBox, wait for init
```

On the first run `xtask`:
- clones seL4 17.0.0, seL4_tools and util_libs into `kernel/` at pinned commits, and applies `kernel/patches` (ADR-17);
- creates `.venv` and installs the Python build dependencies;
- builds the kernel.

## Commands

`--platform qemu|vbox` selects the kernel's device tree (default `qemu`, ADR-16).

| Command | What it does |
|---|---|
| `cargo xtask build [--platform P] [--release]` | Build kernel, `init` and the elfloader boot image |
| `cargo xtask run [--platform P] [--release]` | QEMU: boot with HVF/KVM if available, else TCG. VirtualBox: rebuild the disk and start the VM window |
| `cargo xtask test [--verbose]` | Automated QEMU boot tests: wait for expected serial output |
| `cargo xtask check` | `fmt --check`, `clippy -D warnings`, unit tests (Definition of Done) |
| `cargo xtask budget [--save]` | Measure resource and simplicity budgets on QEMU, compare with `budget.json` |
| `cargo xtask bench [runs]` | Boot timings (valid only with HVF/KVM), write `target/bench.json` |
| `cargo xtask image [--release]` | VirtualBox boot disk `target/vbox/disk.img`: GPT, EFI system partition, `\EFI\BOOT\BOOTAA64.EFI` |
| `cargo xtask vbox-create` | Create the VirtualBox VM `sel4-os` with the supported devices |
| `cargo xtask vbox-test` | Refresh the VM's disk, boot it headless, wait for `INIT READY` in `target/vbox/serial.log` |
| `cargo xtask clean` | Remove `target/` |

## Layout

```
kernel/config.cmake    seL4 kernel options (the only place they are set)
kernel/CMakeLists.txt  boot image project: kernel + elfloader (ADR-15)
kernel/vbox-arm.dts    VirtualBox's device tree plus a chosen node (ADR-16)
kernel/patches         seL4 patches for VirtualBox and Hypervisor.framework (ADR-17)
servers/init           root task
crates/resource        kernel object and CSlot allocator (host-tested)
support/targets        Rust target spec aarch64-sel4-roottask (from rust-sel4)
xtask                  build/test/measure tool
docs/adr  docs/architecture  docs/deps.md  docs/perf
```
