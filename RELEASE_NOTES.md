# seOS 0.5.0 "hardware-ready" — release notes

seOS is a small operating system for edge devices on the seL4 microkernel, written in Rust. It runs WebAssembly applications, each protected twice: by the WebAssembly sandbox, and by a seL4 process of its own. Version 0.5.0 adds drivers for chips found on real boards (Intel network cards, SD cards, USB sticks) and keeps the CPU's caches right around their DMA, so that the drivers are ready for a board whose devices do not snoop the caches. It still runs on VMs only. seOS is open source under the MIT license.

## Install

- **VirtualBox (ARM, Mac with Apple Silicon):** `cargo xtask release` builds `target/dist/os-0.5.0/os-0.5.0.ova`; import it (**File → Import Appliance**, keep every default) and **Start**. `docs/user-guide/install.md`.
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

## New since 0.4.0

- **Intel network cards** (ADR-55): `nic` drives the 82574L (QEMU's `e1000e`) and the 82576 (`igb`) besides virtio-net. The whole QEMU test suite passes on each.
- **SD cards and USB sticks** (ADR-57): `blk` drives an SD host controller (SDHCI) when there is no NVMe controller, and the system disk can be an SD card; `usbdisk` (root) copies a USB stick's raw blocks.
- **The caches around DMA** (ADR-58): every real-chip driver (NVMe, SDHCI, e1000e, igb, xHCI) and `dmaguard` clean and invalidate the CPU's caches around each DMA. On a `dma-coherent` PCIe bridge (QEMU, VirtualBox) normal builds skip it; the test suites run it.
- **Memory a module asks for is reserved at start** (ADR-56): `--memory 40` gets 36–39 MiB, not 32 or less.
- Fixed: the first ping after boot took up to a second (smoltcp, patched in `vendor/`); with more than 31 programs in `sleep` at once, `sleep` failed.

Earlier versions: `CHANGELOG.md`.

## Measured (QEMU on an Apple M1 unless said)

| | Budget | Measured |
|---|---|---|
| RAM, headless build, idle with `sshd` | ≤ 13 MiB | 12.4 MiB |
| `sshd` listening after the machine starts | ≤ 1 s | 31 ms |
| One IPC round trip (`read_0_ns`) | ≤ 2,000 ns | 248 ns |
| Starting a WebAssembly module (`hello.wasm`) | ≤ 20 ms | 7.7 ms |
| CoreMark, `/bin/aot` against native code | ≤ 2.5 times | 1.69 times (`wasmi`: 7.8 times) |
| Ping to the gateway | ≤ 1 ms | 43 µs |
| `chaos 8`: 8 hours of load, a service, driver or module killed every 5 min (QEMU) | 0 errors | 2.9 million operations, 104 restarts, 0 errors |
| 8 hours of load (VirtualBox) | 0 errors | 1.9 million operations, 0 errors |
| Disk reads, NVMe through `fs` | | 2,808 MB/s (SD card: 6 MB/s, QEMU's card model) |
| Our own code / dependencies | no limit / ≤ 32 | 51,468 lines of Rust / 24 |

## Known limitations

- `docs/security/known-limits.md`: DMA confined in software (no IOMMU on these VMs), the caches around DMA not verified on hardware (every device here snoops), randomness from software only, `sysinit` not started again if it ends.
- A module gets 16 MiB of memory unless its manifest or `run --memory` asks for more, up to 1 GiB; a program takes at most a quarter of the programs' RAM (about 230 MiB on a 1 GB machine), and a module may get a little less than it asked for (known limits).
- Apple Silicon Macs only; VirtualBox for ARM is still new. One CPU.
- SSH gives every session a terminal, so `ssh host cmd` changes line ends in binary output (use `scp`).
- The desktop of 0.1.0 is still there, but frozen (no new work on it).
