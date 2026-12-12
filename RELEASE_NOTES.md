# seOS 0.6.0 — release notes

seOS is a small operating system for ARM64 edge devices: the seL4 microkernel (MCS), a Rust `no_std` user space, and WebAssembly applications, each in a seL4 process of its own. 0.6.0 is the first release since 0.4.0 (0.5.0 was prepared but never published). It adds:
- drivers for real chips: Intel 82574L and 82576 network cards, SD host controllers, USB mass storage;
- cache maintenance around DMA;
- on QEMU, an IOMMU (SMMUv3) driven from user space;
- on QEMU, a hardware watchdog.

## What this release is not

Read this first; each point is detailed below or in the linked documents.

- **Not formally verified.**
  - seL4 is verified for specific configurations, and seOS runs outside all of them: EL1 on `qemu-arm-virt` and VirtualBox, with 4 small kernel patches.
  - The `--assured` build uses an unpatched seL4 17.0.0 in the options of `AARCH64_MCS_verified`, but on a platform with no verified configuration.
  - User space is tested, not proven, apart from a few properties of `dmaguard`'s checks and of `init` (6 Kani harnesses).
  - Details: `docs/security/tcb.md`.
- **Not run on hardware.**
  - It runs on QEMU (Hypervisor.framework) and VirtualBox ARM64 on Apple silicon only. The new drivers are exercised against QEMU's device models.
  - Cache maintenance cannot be observed on these VMs, because every emulated device snoops.
- **The IOMMU and the watchdog exist on QEMU only.** VirtualBox ARM offers neither, so the OVA has DMA confined in software (`dmaguard`) and no automatic reset after a hang.
- **One CPU, and no update mechanism:** an upgrade is a reinstall.

## Changes since 0.4.0

| Change | Evidence | Limits |
|---|---|---|
| **An IOMMU on QEMU** (ADR-59): `dmaguard` programs QEMU's SMMUv3 from user space, giving each PCI device a stage-2 map of exactly its driver's zones; every other device, and all DMA while the SMMU is off, is aborted. The kernel is unchanged | `dmatest smmu`: `dmaguard` lets a bad NVMe command through on purpose, and the SMMU stops the disk controller, leaving the target page unchanged. **Control run without the SMMU: the page was overwritten.** The whole suite passes through the SMMU with virtio, both Intel cards and an SD card | QEMU only (`cargo xtask … --iommu`). fw-cfg, ramfb and virtio-mmio are not behind it. Network throughput on QEMU −32% (emulated translation) |
| **A hardware watchdog on QEMU** (ADR-60): an Intel 6300ESB, fed by `svcmgr` after each answer from `init`; one minute without a feed resets the machine (five during the boot) | `wdtest`: `init` hangs for good, and the machine is at the login prompt again 70 s later | QEMU only. A reset loses the hung state |
| Intel 82574L (`e1000e`) and 82576 (`igb`) in `nic`, through `dmaguard` (ADR-55) | The whole QEMU suite with each card as card 0: SSH, SFTP across a driver crash, the WebAssembly web server, the DMA attack tests, power cuts, UEFI boot | QEMU models only: no PHY, EEPROM or link negotiation of a real card |
| SDHCI (ADMA2) in `blk`; the system disk can be an SD card; USB sticks as raw blocks (`usbdisk`) (ADR-57) | The whole suite with the disk on an SD card; `e2fsck` on the host is clean afterwards | No voltage switching or tuning. 6 MB/s on QEMU, whose card model moves one byte at a time. Sticks: no file system is mounted |
| Cache maintenance around DMA in every real-chip driver and `dmaguard` (ADR-58) | Test builds run the operations on every path; a failed call panics | Skipped when the PCIe bridge is `dma-coherent` (QEMU, VirtualBox), as Linux does. When run: NVMe read −20%, file read −56%, file write −15% |
| Memory a WebAssembly module asks for is reserved at start (ADR-56) | `--memory 40` reaches 36–39 MiB on both engines (was 32 or less) | A module may still get a little less than it asked for |
| Fixed: the first ping after boot took up to 1 s | smoltcp rate-limited ARP for the whole neighbor cache; now per address (`vendor/smoltcp`). The gateway's ARP comes 11 ms after the DNS server's (was 1,018 ms) | |
| Fixed: `blk` could resend a finished request to the disk | It read two request bits in the opposite order to `fs`'s clearing them | Found by review, never observed |
| Fixed: more than 31 programs in `sleep` made `sleep` fail | Self-test `sleepers` (48 at once) | |
| `/etc/os-release`; System Info shows the release's version (it showed 0.2.0) | | |

Every change: `CHANGELOG.md`; the reasoning, with rejected alternatives: `docs/adr/`.

## Measurements

**Conditions:**
- QEMU 11.1.1 with Hypervisor.framework on an Apple M1, 256 MB guest, one vCPU, no SMMU.
- Median of 3 boots (`cargo xtask bench 3`), 12/12/2026, with the range of the 3.
- **The host was busy** (load 3–7), so read these as orders of magnitude. Every guest-side time includes the host's scheduling of the vCPU.

| Metric | Budget | Median (range) | What it measures |
|---|---|---|---|
| IPC round trip, `fs` call with no work (`read_0_ns`) | ≤ 2,000 ns | 245 ns (245–251) | seL4 fastpath to a passive server and back |
| Spawn and exit a program | ≤ 5 ms | 267 µs (239–287) | |
| Start a WebAssembly module (`hello.wasm`) | ≤ 20 ms | 8.3 ms | |
| CoreMark, `/bin/aot` (Wasmtime, precompiled, signed) vs native | ≤ 2.5× | 1.73× (`wasmi`: 7.9×) | |
| Ping to the gateway | ≤ 1 ms | 41 µs (39–45) | Guest to QEMU's user-mode network; host-local |
| TCP to the host | ≥ 20 Mbit/s | 135 Mbit/s (133–138) | Through QEMU's user-mode network |
| File read / write through `fs` | — | 2,723 / 370 MB/s (901–2,852 / 241–442) | NVMe on QEMU, backed by the host's page cache: **not a disk speed**; the spread is the busy host |
| RAM in use, headless, idle with `sshd` | ≤ 13 MiB | 12.4 MiB | `cargo xtask budget` |
| `sshd` listening after the machine starts | ≤ 1 s | 31 ms | `cargo xtask budget` |
| Lines of Rust (own code) / dependencies | — / ≤ 32 | 52,095 / 24 | `cargo xtask budget`, `docs/deps.md` |

**Robustness** (run on 0.4.0, 5–6/12/2026, not repeated for 0.6.0):
- **`cargo xtask chaos 8`:** 8 hours of mixed load (files, pipes, network, programs, WebAssembly modules), with a random service, driver or module killed every 5 minutes. Result: 2.9 million operations, 96 kills, 0 errors.
  - An error is any failed operation or any data read back wrong.
  - Failures within 10 s of a kill may be excused; none were.
- **`soak` on VirtualBox:** 8 hours, 1.9 million operations, 0 errors.

## Reproduce

- **Build and test:**
  - `cargo xtask test --headless`: the full QEMU suite, about 10 minutes, including the watchdog test.
  - Add `--iommu` for the SMMU and its attack test, `--e1000e` or `--igb` for an Intel card, `--sd` for an SD card.
  - Further suites: `vbox-test --headless`, `wasi-test --headless` (the official `wasi-testsuite`, both engines), `check` (clippy, host tests, Kani).
  - Requirements: `brew bundle`. The nightly toolchain is pinned in `rust-toolchain.toml`.
- **Measurements:** `cargo xtask bench 3` and `cargo xtask budget`. Run them on an idle Mac; `bench` warns when the host is busy.
- **Kernel:** seL4, seL4_tools and util_libs 17.0.0, pinned in `xtask/src/main.rs`. seOS's 4 kernel patches and 1 tools patch are in `kernel/patches*`; ADR-17 and ADR-20 give the reasons. `kernel/config.cmake` and `kernel/assured.cmake` hold every kernel option.
- **The release files:** `SHA256SUMS` beside the OVA.

## Install

- **VirtualBox 7.2+ on Apple silicon:** import `os-0.6.0.ova` (**File → Import Appliance**, keep the defaults) and **Start**. `docs/user-guide/install.md`.
- **QEMU, headless** (serial console and SSH): `cargo xtask run --headless`, with `--iommu` for the SMMU. `docs/user-guide/headless.md`.
- **Accounts:** `root`, `alice` (may `sudo`) and `bob` start with their names as passwords. Each must set a new password at its first console login, and SSH refuses an account until it has.
- **Open to the network by default:** SSH (22), the web servers (80, 8443), mDNS and ping. Everything else inbound is blocked (`/etc/firewall`).

## Known limitations

The full list, with the reason and the plan for each: `docs/security/known-limits.md`. The ones most likely to matter:
- A bug in the `wasmi` interpreter could let a module escape its memory. `/bin/aot` runs only modules signed on the build machine.
- **Randomness is software-only:** counter jitter, the RTC and a seed kept on disk. Measured min-entropy is 0.31–0.92 bits per sample.
- **Unwritten changes:** a crash or power cut loses up to a second of them. The ext3 journal keeps the file system consistent.
- **SSH:** password guessing is slowed (3 tries per connection) but there is no lockout.
- **Restarts:** `sysinit`, which starts the servers and holds their devices, is not restarted if it ends. On QEMU the watchdog does not catch this, because `svcmgr` and `init` still run.
- **USB:** root ports only, US keyboard layout.
- **The desktop** is frozen at its 0.1.0 features.

## Reporting problems

Security issues: `SECURITY.md` (private report, answer within 7 days). Anything else: an issue in the repository.

## Licence

MIT (`LICENSE`). Third-party licences: `THIRD_PARTY_LICENSES.md`. The GPL-2.0 kernel's source: `LICENSING.md`.
