# seOS 0.5.0 — release notes

seOS is a small operating system for ARM64 edge devices: the seL4 microkernel (MCS), a Rust `no_std` user space, and WebAssembly applications, each in a seL4 process of its own. 0.5.0 adds drivers for real chips (Intel 82574L and 82576 network cards, SD host controllers, USB mass storage), and cache maintenance around DMA for machines whose devices do not snoop the CPU's caches.

## What this release is not

Read this first; each point is detailed below or in the linked documents.

- **Not formally verified.** seL4 is verified for specific configurations; seOS runs outside all of them (EL1 on `qemu-arm-virt` and VirtualBox, with 4 small kernel patches). The `--assured` build uses an unpatched seL4 17.0.0 in the options of `AARCH64_MCS_verified`, on a platform with no verified configuration. User space is tested, not proven, apart from a few properties of `dmaguard`'s checks and of `init` (6 Kani harnesses). `docs/security/tcb.md`.
- **Not run on hardware.** It runs on QEMU (Hypervisor.framework) and VirtualBox ARM64 on Apple silicon only. The new drivers are exercised against QEMU's device models. Cache maintenance cannot be observed on these VMs, because every emulated device snoops. The tests show that each call is made and succeeds, not that none is missing.
- **No IOMMU.** DMA is confined in software: drivers cannot program DMA themselves, and `dmaguard` checks every address they ask for (ADR-51).
- **One CPU, no update mechanism, no watchdog.** An upgrade is a reinstall. A kernel or root-task panic halts the machine.

## Changes since 0.4.0

| Change | Evidence | Limits |
|---|---|---|
| Intel 82574L (`e1000e`) and 82576 (`igb`) in `nic`, through `dmaguard` (ADR-55) | The whole QEMU suite with each card as card 0 (`cargo xtask test --headless --e1000e`, `--igb`): SSH, SFTP across a driver crash, the WebAssembly web server, the DMA attack test, power cuts, UEFI boot | QEMU models only: no PHY, EEPROM or link negotiation of a real card |
| SDHCI (ADMA2) in `blk`; the system disk can be an SD card; USB sticks as raw blocks (`usbdisk`) (ADR-57) | The whole suite with the disk on an SD card (`--sd`); `e2fsck` on the host is clean afterwards | No voltage switching or tuning; 6 MB/s on QEMU, whose card model moves one byte at a time. Sticks: no file system is mounted |
| Cache maintenance around DMA in every real-chip driver and `dmaguard` (ADR-58) | The test builds run the operations on every path (NVMe, SD, Intel, xHCI, USB); a failed call panics | Skipped when the PCIe host bridge is `dma-coherent` (QEMU, VirtualBox), as Linux does. Costs, measured A/B on the same host: NVMe read −20%, file read −56%, file write −15% |
| Memory a WebAssembly module asks for is reserved at start (ADR-56) | `crash.wasm alloc`: `--memory 40` reaches 36–39 MiB on both engines (was 32 or less) | A module may still get a little less than it asked for (known limits) |
| Fixed: the first ping after boot took up to 1 s | smoltcp 0.14 rate-limited ARP for the whole neighbor cache; now per address (`vendor/smoltcp`, patch prepared for upstream). Packet capture: the gateway's ARP 11 ms after the DNS server's, was 1,018 ms | |
| Fixed: `blk` could resend a finished request to the disk | It read the request bits in the wrong order against `fs`'s clearing order. Rare, as a time slice had to end between two loads | Found by review, never observed |
| Fixed: more than 31 programs in `sleep` at once made `sleep` fail | Self-test `sleepers` (48 at once) | |
| Fixed: the desktop's System Info showed version 0.2.0 | `/etc/os-release` and System Info show 0.5.0 | |

Every change: `CHANGELOG.md`; the reasoning, with rejected alternatives: `docs/adr/`.

## Measurements

QEMU 11.1.1 with Hypervisor.framework on an Apple M1, 256 MB guest, one vCPU. Median of 3 boots (`cargo xtask bench 3`), 10/12/2026, with the range of the 3. **The host was not idle** (load 6–11: an editor and Wi-Fi daemons), so read these as orders of magnitude. Every guest-side time includes the host's scheduling of the vCPU.

| Metric | Budget | Median (range) | What it measures |
|---|---|---|---|
| IPC round trip, `fs` call with no work (`read_0_ns`) | ≤ 2,000 ns | 248 ns (246–252) | seL4 fastpath to a passive server and back |
| Spawn and exit a program | ≤ 5 ms | 238 µs (236–336) | |
| Start a WebAssembly module (`hello.wasm`) | ≤ 20 ms | 7.7 ms | |
| CoreMark, `/bin/aot` (Wasmtime, precompiled, signed) vs native | ≤ 2.5× | 1.69× (`wasmi`: 7.8×) | |
| Ping to the gateway | ≤ 1 ms | 43 µs (39–45) | Guest to QEMU's user-mode network; host-local |
| TCP to the host | ≥ 20 Mbit/s | 143 Mbit/s (138–143) | Through QEMU's user-mode network |
| File read / write through `fs` | — | 2,808 / 524 MB/s (2,438–2,838 / 458–527) | NVMe on QEMU, backed by the host's page cache: **not a disk speed** |
| RAM in use, headless, idle with `sshd` | ≤ 13 MiB | 12.4 MiB | `cargo xtask budget` |
| `sshd` listening after the machine starts | ≤ 1 s | 31 ms | `cargo xtask budget` |
| Lines of Rust (own code) / dependencies | — / ≤ 32 | 51,468 / 24 | `cargo xtask budget`, `docs/deps.md` |

**Robustness** (run on 0.4.0, 5–6/12/2026, not repeated for 0.5.0):
- **`cargo xtask chaos 8`:** 8 hours of mixed load (files, pipes, network, programs, WebAssembly modules), with a random service, driver or module killed every 5 minutes. Result: 2.9 million operations, 96 kills, 0 errors.
  - An error is any failed operation or any data read back wrong.
  - Failures within 10 s of a kill may be excused; none were.
- **`soak` on VirtualBox:** 8 hours, 1.9 million operations, 0 errors.

## Reproduce

- **Build and test:**
  - `cargo xtask test --headless`: the full QEMU suite, about 10 min.
  - Further suites: `vbox-test --headless`, `wasi-test --headless` (the official `wasi-testsuite`, both engines), `check` (clippy, host tests, Kani).
  - Requirements: `brew bundle`. The nightly toolchain is pinned in `rust-toolchain.toml`.
- **Measurements:** `cargo xtask bench 3` and `cargo xtask budget`. Run them on an idle Mac; `bench` warns when the host is busy.
- **Kernel:** seL4, seL4_tools and util_libs 17.0.0, pinned in `xtask/src/main.rs`. seOS's 4 kernel patches and 1 tools patch are in `kernel/patches*`; ADR-17 and ADR-20 give the reasons. `kernel/config.cmake` and `kernel/assured.cmake` hold every kernel option.
- **The release files:** `SHA256SUMS` beside the OVA.

## Install

- **VirtualBox 7.2+ on Apple silicon:** import `os-0.5.0.ova` (**File → Import Appliance**, keep the defaults) and **Start**. `docs/user-guide/install.md`.
- **QEMU, headless** (serial console and SSH): `cargo xtask run --headless`. `docs/user-guide/headless.md`.
- **Accounts:** `root`, `alice` (may `sudo`) and `bob` start with their names as passwords. Each must set a new password at its first console login, and SSH refuses an account until it has.
- **Open to the network by default:** SSH (22), the web servers (80, 8443), mDNS and ping. Everything else inbound is blocked (`/etc/firewall`).

## Known limitations

The full list, with the reason and the plan for each: `docs/security/known-limits.md`. The ones most likely to matter:
- A bug in the `wasmi` interpreter could let a module escape its memory. `/bin/aot` runs only modules signed on the build machine.
- **Randomness is software-only:** counter jitter, the RTC and a seed kept on disk. Measured min-entropy is 0.31–0.92 bits per sample.
- **Unwritten changes:** a crash or power cut loses up to a second of them. The ext3 journal keeps the file system consistent.
- **SSH:** password guessing is slowed (3 tries per connection) but there is no lockout.
- **Restarts:** `sysinit`, which starts the servers and holds their devices, is not restarted if it ends.
- **USB:** root ports only, US keyboard layout.
- **The desktop** is frozen at its 0.1.0 features.

## Reporting problems

Security issues: `SECURITY.md` (private report, answer within 7 days). Anything else: an issue in the repository.

## Licence

MIT (`LICENSE`). Third-party licences: `THIRD_PARTY_LICENSES.md`. The GPL-2.0 kernel's source: `LICENSING.md`.
