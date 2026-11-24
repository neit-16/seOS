# seOS 0.3.0 "edge preview" — release notes

seOS is a small operating system for edge devices on the seL4 microkernel, written in Rust. Version 0.3.0 runs WebAssembly applications, each protected twice: by the WebAssembly sandbox, and by a seL4 process of its own. A module that crashes, loops or takes all the memory it may harms no one else: the SSH session stays open and the other modules run on. seOS is open source under the MIT license.

## Install

- **VirtualBox (ARM, Mac with Apple Silicon):** `cargo xtask release` builds `target/dist/os-0.3.0/os-0.3.0.ova`; import it (**File → Import Appliance**, keep every default) and **Start**. `docs/user-guide/install.md`.
- **The headless build** (no screen, a serial console and SSH): `cargo xtask run --headless` on QEMU, or `cargo xtask vbox-test --headless`; `docs/user-guide/headless.md`.

## Requirements

- A Mac with Apple Silicon (M1 or later), macOS 13 or later.
- Oracle VirtualBox 7.2 or later, or QEMU (`brew bundle`).

## Accounts

| User | Password | Notes |
|---|---|---|
| `alice` | `alice` | Administrator (may use `sudo`) |
| `bob` | `bob` | Ordinary user |
| `root` | `root` | |

Every account must choose a new password at its first login, on the console. SSH refuses an account until it has.

## New since 0.2.0

- **WebAssembly modules** (`run app.wasm`, WASI Preview 1): each in a process of its own; files only in the directories it is given, network only as its rules allow (`app.toml` beside the module, or `--dir`, `--net`); as daemons from `/etc/services`. Examples in Rust, C and Go.
- **Limits** for each module: memory (16 MiB by default, up to 1 GiB) and CPU (it stops after about 30 s of computing without input or output). `crash.wasm` shows a module failing every way; `cargo xtask demo-edge` runs the whole demo.
- **Memory as programs grow**, without overcommit or an OOM killer: no program takes more than its share, and the services and `sshd` keep theirs (ADR-39).
- **The network card's driver in a process of its own** (`nic`): it restarts without breaking connections.
- **Open source** under MIT (`LICENSE`, `LICENSING.md`); contributions signed off under the Developer Certificate of Origin (`CONTRIBUTING.md`).

## Measured (QEMU on an Apple M1 unless said)

| | Budget | Measured |
|---|---|---|
| RAM, headless build, idle with `sshd` | ≤ 12 MB | 9.7 MiB |
| `sshd` listening after the machine starts | ≤ 1 s | 23 ms |
| Starting a WebAssembly module (`hello.wasm`) | | 9.2 ms |
| A WebAssembly web server, inside seOS | | 228 MB/s |
| Ping to the gateway while a module loops | ≤ 1 ms | 0.12 ms (0.35 ms in `demo-edge`) |
| 8 hours of load with modules crashing (VirtualBox) | 0 errors | 1.9 million operations, 0 errors, 0 service restarts |
| Our own code / dependencies | no limit / ≤ 32 | 34,547 lines of Rust / 20 |

## Known limitations

- `docs/security/known-limits.md`: drivers trusted with DMA (no IOMMU), randomness from software only, no journal on the disk.
- Several misbehaving programs together can fill the programs' share of RAM; other programs then fail to start, while services and `sshd` keep theirs.
- WebAssembly: 26 of WASI Preview 1's 46 calls (all of them); 10,000 functions a module at most.
- Apple Silicon Macs only; VirtualBox for ARM is still new. One CPU.
- SSH gives every session a terminal, so `ssh host cmd` changes line ends in binary output (use `scp`).
- The desktop of 0.1.0 is still there, but frozen (no new work on it).
