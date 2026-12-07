# seOS 0.4.0 "fortress" — release notes

seOS is a small operating system for edge devices on the seL4 microkernel, written in Rust. It runs WebAssembly applications, each protected twice: by the WebAssembly sandbox, and by a seL4 process of its own. Version 0.4.0 adds the rest of WASI (Preview 1 complete, Preview 2 components), a second engine for signed, precompiled modules, and moves every driver into a process of its own that restarts on its own. seOS is open source under the MIT license.

## Install

- **VirtualBox (ARM, Mac with Apple Silicon):** `cargo xtask release` builds `target/dist/os-0.4.0/os-0.4.0.ova`; import it (**File → Import Appliance**, keep every default) and **Start**. `docs/user-guide/install.md`.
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

## New since 0.3.0

- **All of WASI Preview 1**, checked by the official `wasi-testsuite` (81 of 81 on each engine), links included. SQLite, QuickJS and ripgrep run as released.
- **A second engine** (ADR-42): modules compiled ahead of time on the build machine and signed (`cargo xtask aot`) run on Wasmtime (`/bin/aot`), 1.5–2 times native code's time instead of 7–13 on `wasmi`. `init` checks the signature before any byte becomes executable.
- **WASI Preview 2 components** (ADR-43): `wasi:cli`, `io`, `clocks`, `random`, `filesystem`, `sockets` and `wasi:http`, served and outgoing, with the same rights and limits as modules.
- **Packet-filter plugins in WebAssembly** (ADR-44): `fw plugin load`.
- **Every driver in a process of its own** (earlier–37): `blk` (NVMe), `nic` (network), `usb` (xHCI); a driver crash restarts the driver only, unfinished requests are sent again. Without an IOMMU, only `dmaguard` programs DMA and checks every address (ADR-51, Kani-proven checks).
- **The MCS kernel** (ADR-47): a CPU budget per service; passive servers keep IPC on seL4's fastpath.
- **Crash safety** (ADR-52): the system partition is ext3 with a journal; `fsync`; power cuts during writes leave `e2fsck` clean.
- **`sysinit`** (ADR-54) starts the servers and holds the devices; the root task is 3,923 lines. `cargo xtask build --assured` runs seOS on seL4 without seOS's patches (ADR-53). What is proven, trusted and tested: `docs/security/tcb.md`.

## Measured (QEMU on an Apple M1 unless said)

| | Budget | Measured |
|---|---|---|
| RAM, headless build, idle with `sshd` | ≤ 13 MiB | 12.3 MiB |
| `sshd` listening after the machine starts | ≤ 1 s | 31 ms |
| One IPC round trip (`read_0_ns`) | ≤ 2,000 ns | 252 ns |
| Starting a WebAssembly module (`hello.wasm`) | ≤ 20 ms | 9.7 ms |
| CoreMark, `/bin/aot` against native code | ≤ 2.5 times | 1.67 times (`wasmi`: 7.9 times) |
| Ping to the gateway | ≤ 1 ms | 41 µs |
| `chaos 8`: 8 hours of load, a service, driver or module killed every 5 min (QEMU) | 0 errors | 2.9 million operations, 104 restarts, 0 errors |
| 8 hours of load (VirtualBox) | 0 errors | 1.9 million operations, 0 errors |
| Our own code / dependencies | no limit / ≤ 32 | 49,530 lines of Rust / 23 |

## Known limitations

- `docs/security/known-limits.md`: DMA confined in software (no IOMMU on these VMs), randomness from software only, `sysinit` not started again if it ends.
- A module gets 16 MiB of memory unless its manifest or `run --memory` asks for more, up to 1 GiB; a program takes at most a quarter of the programs' RAM (about 230 MiB on a 1 GB machine).
- Apple Silicon Macs only; VirtualBox for ARM is still new. One CPU.
- SSH gives every session a terminal, so `ssh host cmd` changes line ends in binary output (use `scp`).
- The desktop of 0.1.0 is still there, but frozen (no new work on it).
