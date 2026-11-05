# os — an operating system on seL4, written in Rust

Architecture decisions: [`docs/adr/`](docs/adr/).

## First-time setup

You need:

| Tool | macOS (Apple Silicon or Intel) | Ubuntu/Debian x86_64 |
|---|---|---|
| rustup | https://rustup.rs | https://rustup.rs |
| x86_64 cross compiler | `brew install x86_64-elf-gcc` | built in (`gcc`) |
| cmake, ninja, python3 | `brew install cmake ninja python` | `apt install cmake ninja-build python3-venv` |
| QEMU | `brew install qemu` | `apt install qemu-system-x86` |
| GRUB + xorriso (only for `iso`/VirtualBox) | not supported yet, use a Linux machine | `apt install grub-pc-bin grub-common xorriso mtools` |

You do not install the Rust toolchain by hand: `rust-toolchain.toml` pins the nightly and rustup fetches it.

```sh
cargo xtask run      # build kernel + init, boot on QEMU (quit with Ctrl-A then X)
```

On the first run `xtask`:
- clones seL4 17.0.0 into `kernel/seL4`;
- creates `.venv` and installs the Python build dependencies;
- builds the kernel.

## Commands

| Command | What it does |
|---|---|
| `cargo xtask build [--release]` | Build the kernel and `init` |
| `cargo xtask run [--release]` | Build, then boot on QEMU (q35, 256 MB, VirtualBox-like CPU) |
| `cargo xtask test [--verbose]` | Automated boot tests: wait for expected serial output |
| `cargo xtask check` | `fmt --check`, `clippy -D warnings`, unit tests (Definition of Done) |
| `cargo xtask budget [--save]` | Measure resource and simplicity budgets, compare with `budget.json` |
| `cargo xtask bench [runs]` | Measure timings (valid only with KVM), write `target/bench.json` |
| `cargo xtask iso` | Build `target/os.iso` (GRUB2 multiboot2) for VirtualBox |
| `cargo xtask vbox-create` | Create the VirtualBox VM with the supported devices (run on an x86_64 host) |
| `cargo xtask clean` | Remove `target/` |

## Layout

```
kernel/config.cmake    seL4 kernel options (the only place they are set)
servers/init           root task
crates/resource        kernel object and CSlot allocator (host-tested)
support/targets        Rust target spec x86_64-sel4-roottask (from rust-sel4)
xtask                  build/test/measure tool
docs/adr  docs/architecture  docs/deps.md  docs/perf
```
