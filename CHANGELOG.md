# Changelog

## Unreleased

- seOS's own code is now licensed under MIT OR Apache-2.0, at your option (`LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`). Releases up to and including 0.7.0 stay MIT only.
- Contact: a Contact section in the README, where to talk in CONTRIBUTING, the maintainer's email in SECURITY and the code of conduct; a feature request template, a pull request template and a link to Discussions.
- **`wasmi` 2.0.6** (was 2.0.2), with upstream's fixes for untrusted modules:
  - an element segment is checked against its table before its items are evaluated (2.0.4);
  - deeply nested constant expressions no longer overflow the stack (2.0.5).
  - The store-lane fix that seOS carried in `vendor/wasmi_ir` is upstream since 2.0.3, so that copy is gone.
- **Security docs brought up to date:** the known limits (the update key, the root task's size) and the trusted code base (`docs/security/tcb.md`: line counts measured again, the Intel and SD drivers, the IOMMU on QEMU).

## 0.7.0 — the first public release

- **Docs:**
  - the README, the install guide, the WebAssembly and network guides rewritten short and plain;
  - a threat model (`docs/security/threat-model.md`);
  - seL4 trademark notes;
  - the README says seOS was built with Claude Code.
- **CI** runs on `macos-15` (GitHub no longer runs `macos-14`), and can be started by hand.
- Issue template, and a private link for security reports.
- Update bundles are signed with the release key (`RELEASE_NOTES.md`).

### Real WebAssembly software, compared byte for byte

- **`cargo xtask workloads`** (ADR-66): ten programs built from their released sources run on seOS, on both engines:
  - zstd, brotli, xz;
  - Lua, CPython 3.15;
  - Rust's `image` with SIMD, tract with an ONNX model, RustCrypto;
  - nlohmann/json with C++ exceptions;
  - Go through TinyGo.
- **Every output is compared, byte for byte, with Wasmtime's on the Mac**, and timed against a native build.
- **Every program that loads gives the same bytes.** `/bin/aot` runs all ten. `wasmi` refuses four when they load, saying why: exceptions (Lua, C++), and its module limits (brotli's data segments, TinyGo's parameters).
- **TinyGo is built with `-gc=boehm`:** its default garbage collector made the Go program 18 times slower on `/bin/aot` (20.35 s, now 1.12 s) and 26 times on `wasmi` (156 s, now 5.9 s). The user guide says so.
- **CPython 3.15** (the official WASI build) runs on both engines, with `--memory 96` on a 1 GB machine.
- **Tools** for the build machine, pinned: wasi-sdk 34 (C++ exceptions, `setjmp`/`longjmp`) and Wasmtime 51's command line.
- **Every program runs**:
  - the module limits are the web's, not `wasmi`'s strict ones, so brotli, TinyGo and multi-memory modules run on `wasmi`;
  - what `wasmi` cannot take (exceptions) runs on `/bin/aot` when its signed `.aot` is beside it, and `run` says so.
- **Updates, after an open-source review:**
  - `update apply` refuses an older release unless `--downgrade`, and refuses another machine's bundle (the machine is in the signed header; bundles are now `seOSupd2`);
  - a release build stops without its update key (`SEOS_UPDATE_KEY`).
- **Also:** CI that can run (fmt, clippy, host tests on macOS); README and known limits brought up to date; `xtask` split into modules by job; dependencies optimized in test builds.
- **Fixed:** `init`'s RTC self-test could hang a VirtualBox boot (its alarm wait had no limit).

### WebAssembly's specification tests on both engines

- **`cargo xtask spec`** (ADR-65): WebAssembly/testsuite (WebAssembly 3.0 and the proposals outside it, 287 files) on seOS, on `wasmi` and on Wasmtime, with a table by proposal.
  - About 65,000 checks per engine, in 3 minutes. No failure outside 10 explained exceptions.
  - A module needing a proposal the engine lacks is refused when it loads, never run wrong. An engine refusing a module whose proposals it claims fails the test.
- **More proposals:**
  - `wasmi` (`/bin/wasm`): memory64, custom page sizes, wide arithmetic;
  - Wasmtime (`/bin/aot`): GC, exceptions, typed function references, non-null `externref`, custom page sizes.
  - The cost: `/bin/aot` +79 KB, `/bin/wasm` +2 KB, no new crate on seOS.
- **`fs`:** reading ahead no longer pushes modified metadata out of the cache. A small cache (`cache_kib=128`) wrote a transaction in the middle of a request on any sequential read. A transaction the cache still has to force is logged.

### Applying updates, going back on its own

- **Remote updates, end to end** (ADR-64):
  - `update apply <bundle>`: checks the bundle, writes it to the slot not running, reads it back, puts that slot on trial and restarts;
  - `update fetch <url>`: downloads a bundle, then applies it;
  - `update rollback`, `update status`.
- **The slots' state** (`crates/slots`): two copies on the raw `seos-state` partition, each with a sequence number and a CRC-32, so a power cut while writing one leaves the other.
- **The chooser** gives a new system 2 tries and starts the old one once they are spent; an image the firmware refuses ends its trial at once.
- **`svcmgr`:**
  - confirms a new system after a minute with no crash;
  - restarts the machine if it is not confirmed 5 minutes after boot.
- **`fs`:**
  - mounts the system slot the chooser started;
  - only root may write, only the slot not running, and only after the data partition is synced.
- **Tests on QEMU (UEFI) and VirtualBox:**
  - A to B, then B to A;
  - a refused boot image;
  - a power cut while writing.
  - `e2fsck` runs on the host after each.
- **Speed:** writing and reading back a 20 MB bundle takes 0.3 s on QEMU.
- **Fixed before release:** a slot write right after a file change could leave the data partition's free-block count one off after a power cut (`e2fsck`). `fs` now syncs the file system before any raw slot I/O.
- User guide: `docs/user-guide/updates.md`.

### The A/B disk, signed update bundles

- **The A/B disk** (ADR-62):
  - The ESP holds `boot/chooser`, a UEFI application with no dependency that starts boot slot A from a raw partition. The two boot slots hold the elfloader's image; the slots' state partition follows.
  - The data partition (ext3) is `/`, with `/etc`, `/home` and `/usr/local`.
  - Two system slots (ext2, read-only at run time) hold `/bin`, `/sbin` and `/usr`.
  - `fs` mounts both through one shared block cache. A disk with one partition still mounts.
- **Programs installed on a machine go to `/usr/local/bin`**, first in the default `PATH`; `/bin` is read-only. On test disks the test suites moved to `/usr/local/share/wasm-tests`.
- **Signed update bundles** (ADR-63):
  - `cargo xtask update-bundle` makes one (9.9 MB for VirtualBox);
  - `update verify <bundle>` checks a bundle's signer, signature and every part before anything is written.
- `uname`; `/usr/lib/os-release` (moved from `/etc`, which an update keeps).
- Fixed: `wdtest` waits for the watchdog's first feed: on an SD card `svcmgr` starts after the login prompt.

### A software watchdog on every machine

- **A software watchdog** (ADR-61): a thread of `devices`, at `init`'s priority with 200 µs of CPU each second (MCS), resets the machine 45 s after `svcmgr`'s last feed, on every machine. VirtualBox, which has no watchdog device, now recovers from a hung `init`, `svcmgr` or service (51 s in the test). On QEMU the hardware watchdog stays as the last resort, for a hung kernel; `wdtest hw` tests it alone.
- The "ping while a module loops" check judges the median of 20 replies too.

### The test suite

- The test suite's "ping while a program spins" check judges the median of 20 replies against its 1 ms budget, not the slowest of 5. The slowest depends on the Mac: a packet capture showed delays in QEMU's user-mode network and in waking the vCPU, larger without the spinning program than with it. A broken CPU limit would make most replies slow, and so the median. `METRIC ping_busy_median_us` also prints the slowest.

## 0.6.0

### A hardware watchdog

- **0.6.0** gathers the changes since 0.4.0 (0.5.0 was prepared, never published): release notes for it; `cargo xtask release` builds `os-0.6.0`.
- **The watchdog** (ADR-60): on QEMU, `devices` arms an Intel 6300ESB at start and `svcmgr` feeds it each time `init` answered it. If the kernel, `init`, `devices` or `svcmgr` stops, the machine resets within a minute (five during the boot) and boots again. Armed once, it is locked. VirtualBox has none.
- Test (`wdtest`, test builds): `init` hangs for good; the machine resets and is at the login prompt again 70 s later.
- Fixed: after a reset, `init`'s RTC self-test could wait forever. QEMU's PL031 keeps its state across a reset, so its interrupt could come before anyone listened, and the kernel masked it. The test now acknowledges it first, as `devices` already did.

### An IOMMU on QEMU

- **The SMMU, from user space** (ADR-59): with `cargo xtask <command> --iommu`, QEMU's `virt` has an SMMUv3, and `dmaguard` gives each PCI device a stage-2 map of exactly its driver's zones; every other device, and all DMA while the SMMU is off, is aborted. The kernel is unchanged. `dmaguard`'s own checks stay (VirtualBox has no IOMMU).
- virtio devices accept `VIRTIO_F_ACCESS_PLATFORM`; with `--iommu` QEMU's virtio-net and virtio-rng are modern devices behind the SMMU.
- `dmatest smmu` (test builds): `dmaguard` lets `blk`'s bad command through on purpose and the SMMU must stop the disk controller.
- The whole suite passes with the SMMU on virtio, both Intel cards and the SD card, and without it.

### Caches around DMA (prepared as 0.5.0, never published)

- **The caches around DMA** (ADR-58): `libos::dma` cleans, or cleans and invalidates, the CPU's caches around every DMA in `dmaguard` and the real-chip drivers (NVMe, SDHCI, e1000e, igb, xHCI), through seL4 on each process's own VSpace. Skipped when the PCIe bridge is `dma-coherent` (QEMU, VirtualBox), except in the test suites' build.
- Fixed: the first ping after boot took up to a second. smoltcp held back every new ARP or NDP request for a second after any one; the quiet time is now per address (`vendor/smoltcp`, a patch prepared for upstream).
- Explained: an SD card's 6 MB/s on QEMU is QEMU's card model, which moves one byte and one 512-byte block at a time (`docs/security/known-limits.md`).
- `cargo xtask repeat` takes `--pcap`.
- Fixed: `blk` could send a finished request to the disk again: it read the request bits in the opposite order to `fs`'s clearing them (a time slice ending between the two reads). Found by review.
- Fixed: System Info showed version 0.2.0; it and the new `/etc/os-release` show the release's version.
- Release notes for 0.5.0 "hardware-ready"; `cargo xtask release` builds `os-0.5.0`. A new `bench` baseline.

### SD cards, USB sticks

- **An SD card as the system disk** (ADR-57): `blk` drives an SD host controller (SDHCI, ADMA2) when there is no NVMe controller; `dmaguard` class `SDHCI` checks every descriptor (Kani-proven). `cargo xtask <command> --sd`: QEMU's disk is a 512 MiB SD card; the whole suite passes on it.
- **USB sticks** (ADR-57): `usbdisk` (root) lists them and copies raw blocks to or from a file; USB pipes take class requests on endpoint 0 (`usb::CONTROL`).
- A module's memory asked for by name is reserved at start (ADR-56).

- Fixed: with more than 31 programs in `sleep` at once, `sleep` failed (`devices` has 32 reply objects), and a WebAssembly module's sleep loop then spun. A program now takes at most 24 of them; past that, `devices` answers `Pending` and signals its ready notification at the deadline. 8 stay for services and daemons. Process self-test `sleepers` (48 at once).
- `bench ipcload`: 1 to 32 programs asking `fs` at once (`fs_N_calls_per_s`, `fs_N_over_100us_permille`, `fs_N_slowest_us`).
- `crash.wasm alloc` prints how far it got. Measured: a module may get less memory than `--memory` gave it (`docs/security/known-limits.md`).
- Release notes for 0.4.0; `cargo xtask release` builds `os-0.4.0` (its `VERSION` was still 0.3.0). `bench` warns when the host is busy.
- Measured: on QEMU an SD card reads 6 MB/s and writes 3 MB/s; a USB stick reads 137–185 MB/s and writes 238–249 MB/s.

### Intel network cards

- open items fixed: a restarted server no longer costs `init` capability slots (its old send caps were on two lists); `init`'s timer threads are no longer seconds late after a host stall (the MCS budget is half the wait, no 5 ms cap; at most 340 ms in a 2-hour VirtualBox soak, was 8 s); the UEFI boot passes under `--assured` (QEMU runs it with `acpi=off`, which also gives the usual UEFI boot its power button); `login` backs off when its console is gone.
- **Intel network cards** (ADR-55): `nic` drives the 82574L (QEMU's `e1000e`) and the 82576 (`igb`) besides virtio-net, through `dmaguard` (classes `E1000`, `IGB`: queue 0, 2048-byte buffers, ring bases and every descriptor checked, Kani-proven). `cargo xtask <command> --e1000e` or `--igb`: the whole QEMU suite passes on each card. A `nic` restart waits for the link, so `net` does not take it for a pulled cable.
- `free` shows the slots in untyped pieces; `init` logs free slots at each server restart and a VM fault's FSR. `cargo xtask uefi [--assured]`. `crates/devtree`: what `init` and `sysinit` read from the device tree.

## 0.4.0

### The assured kernel, `sysinit`, the TCB

- **seOS runs on an unpatched seL4** (ADR-53): `cargo xtask <build|test> --assured` builds seL4 17.0.0 without seOS's patches, in the verified MCS configuration's options (EL2), and runs it on QEMU TCG. Every QEMU test passes on it except the UEFI boot.
- **`sysinit`** (ADR-54), an 11th system process: it starts every server and driver and holds their device registers, interrupt lines, DMA memory and `dmaguard`'s windows; drivers call it for `MAP_PCI`, `PCI_IRQ`, `DMA_ALLOC`, `FRAMEBUFFER` (`CAP_SYSINIT`). `init` keeps creating processes, the sessions and its own pages with each server. `root_task_loc` 5,221 → 3,923, a budget gate at 4,000. `crates/caps`: the allocator glue and mapping helpers both share.
- **`docs/security/tcb.md`:** what is proven (not the kernel on these VMs; five Kani properties), what is trusted, what is only tested.
- The ext3 journal sends an NVMe Flush between its steps and at the end of a `sync` when the disk has a volatile write cache (`blk`'s `FLUSH` request). Writes are slower on QEMU (345 MB/s, was 452).
- `chaos 8` (2.9 million operations, 104 service restarts) and an 8-hour VirtualBox soak, 0 errors. Fixed on the way: `sysinit` running out of slots, a shared INTx line left masked after a `dmaguard` restart (a `chaos` hang), two `init` slot leaks.
- `svcmgr` no longer logs a restart `init` already did. The headless RAM budget is 13 MiB (`sysinit`).

### A journal, crashes on purpose, `chaos`

- The system partition is ext3 (ADR-52): `fs` writes metadata through a JBD2 journal (ordered data: file contents first), one transaction per flush, and `mount` replays a committed one. `e2fsck` and Linux replay what seOS writes and the other way round. An ext2 partition still mounts, without crash safety. `fs` prints `fs: / is ext3`.
- A power cut in the middle of writes leaves `e2fsck` clean and a `sync`ed file whole: three cuts during `fsload`, a step of the QEMU and VirtualBox suites. `fsync`: `File::sync_all`, WASI `fd_sync` and `fd_datasync`.
- `cargo xtask chaos <hours>`: a soak with a random service, driver or Wasm module killed every 5 minutes (`bench soak <s> <seed> chaos`). Test builds let root `kill` any service. `svcmgr` adopts daemons a dead `svcmgr` started but had not saved. `libos::net::TcpStream::connect_retry`.
- `dmaguard`'s `BATCH`: a USB interrupt costs two requests (was about six); a key on VirtualBox reaches a reader in 214–568 µs (was 291–842). `dmatest blk` and `dmatest usb`.
- Fixed: a `dmaguard` crash deadlocked `init` (a `DROP` to the new guard); on the desktop, the drivers could not start again after one (`ui` ended first).
- Fixed, found by `chaos 8`: `devices`' timer thread could wake a whole wait late after overrunning its MCS budget (the budget now scales with the wait; a PL031 alarm backs it up on QEMU); a restarted `devices` lost every alarm; a restarted `net` reused ports QEMU's NAT still held; `fs` acted on a "client ended" only at its next request, so a pipe's reader saw its end up to 60 s late. `chaos 8` passes: 96 crashes, 0 errors.
- Diagnosis for long runs: the console live with times (`<log>-live.log`), a silent guest captured from outside (QEMU's `sample`, PC samples, `init`'s black box of TCBs), `cargo xtask timers` and `chaos-one`, `--pcap`.

### `dmaguard`, DMA confined without an IOMMU

- Only `dmaguard` programs DMA (ADR-51), a 10th system process started first. `nic`, `blk`, `usb`, `devices`' virtio-rng and `ui`'s ramfb map their devices' registers read-only. They ask `dmaguard` for every write that can start or aim DMA (`abi::dmaguard`: `REG`, `CONFIG`, `OBJECT`, `SYNC`, `RAMFB_SHOW`).
- Each driver has a **data zone** (buffers, and shadows of its rings) and a **control zone** (the real rings, contexts, PRP lists, DCBAA), which only `dmaguard` writes. An entry is copied once from the shadow, checked (`crates/dmacheck`, proven with Kani in `check`), then shown to the device. A refusal is logged by `init`, which ends the driver; it starts again.
- `dmatest` (test builds, root) has `nic0` ask its card to send from a page of `init`'s: refused, `nic0` restarted, the page unchanged. A step of the QEMU and VirtualBox suites. `lspci` says `DMA: confined by dmaguard (no IOMMU)`.
- QEMU's virtio-mmio card runs as version 2. `nvme` and `xhci` take a `Guard` (`blk` and `usb` implement it). `Nvme::release` is gone: `dmaguard` deletes a dead `blk`'s queues. `resource` counts cap copies per owner.
- `fs_read_mbps` 2,051 → 1,799 (−12 %), `net_tcp_mbps` 95 → 141. A USB key on VirtualBox takes 291–842 µs to reach a reader (was 104–239).
- The VirtualBox test of a typed line no longer races the Terminal's shell starting (`Step::Poll`). VirtualBox records the card's frames when a session fails.

### Passive servers (MCS's fastpath back)

- `ui`, `fs`, `net`, `usb` and programs that serve are passive (ADR-50): a server calls `init::PASSIVE` (`server::run_passive`) and its requests run on their callers' scheduling contexts; its own runs only its interrupts, doorbells and timers. Requests take MCS's fastpath again: one IPC round trip (`read_0_ns`) 336 → 242 ns, a ping to the gateway 138 → 48 µs. `devices` stays active.
- A call that must wait is answered `ipc::Status::Pending`; the server signals the client's ready notification and `libos::Handle::call` asks again. Programs see no change. Pipes, USB transfers, `net`'s waits and `ui`'s reads and events work this way.
- A client killed in the middle of a passive server's request leaves no server stopped: `init` binds the server's own scheduling context back before freeing the client (process self-test `rescue`).
- With passive servers, a service's `cpu` cap limits only the work its interrupts, doorbells and timers wake (`docs/user-guide/services.md`).
- `init_ram_bytes`' budget is 3 MiB. The release OVA's screen references are made again (English UI, the line thanking the seL4 developers). `sftp_big` crashes `nic` in the middle of a 48 MiB download.

### The USB host as its own process, and USB pipes

- `usb` (ADR-49) is the xHCI driver and the HID keyboards and pointers, a built-in service started after `blk`, on desktop and headless builds. `ui` reads keys and pointer events from a page `usb` fills (`abi::HidPage`, `docs/ipc/usb.md`), each event with the time of its interrupt; `ui` loses the caps `xhci`, `usb-irq` and `dma`. Key repeat moved with the keyboard.
- `init` starts every driver with an interrupt (`blk`, `nic`, `usb`) again at once. `usb` is ready again in 30–70 ms; the tests check every start is within 2 s and that keys and the pointer work after `svc restart usb` and `kill usb`. Test builds let root `kill` a driver.
- USB pipes: root's programs connect with `init::USB_CONNECT` and list devices, move up to 64 KiB per transfer on the bulk and interrupt endpoints of devices that are not HID (with a timeout), and clear a stall (`Status::Stalled`, `usb::CLEAR_HALT`). `libos::usb`; `bench usbtest` runs SCSI over a QEMU USB stick.
- Fixed: the HID report descriptor parser could loop for good on a hostile descriptor; `svc list` positions shifted after a service with nothing to run on; `svcmgr` killed right after starting a daemon could start a second copy; the SQLite kill test raced its journal on a busy host.

### The disk's driver as its own process

- `blk` (ADR-48) is the NVMe driver, a built-in service started after `devices` and before `fs`. `fs` keeps the file system and its cache and loses the caps `pci-device`, `pci-irq` and `dma`. The two share `init`'s disk region (the driver's queues and `fs`'s cache, which the disk reads and writes directly) and a page of 31 requests (`abi::BlkPage`, `docs/ipc/blk.md`), with a doorbell each way.
- When `blk` crashes, `init` starts it again at once and the new one sends again every request not yet done: programs see a delay, no error. When `fs` restarts, it waits for its old requests, and `blk` keeps running. Test: `bench blkcrash` writes and reads back 10 MiB through two `blk` crashes.
- `nvme::Nvme::release` deletes a previous driver's I/O queues before the reset: QEMU 11.1.1's NVMe reset leaves its interrupt up (`patches/upstream/qemu-nvme-cq-pending`).
- The kernel is a release build (no assertions) for every build: one IPC round trip 364 → 337 ns.
- ADR-47's addendum: MCS's fastpath skips servers with their own scheduling context, which every seOS server has. Passive servers are.

### The MCS kernel

- The kernel is MCS (ADR-47). Every thread runs on a scheduling context from `init`: a 10 ms round-robin slice by default. `services.conf` and `/etc/services` may cap a service's CPU with `cpu = budget/period` (µs); none is capped by default.
- Servers answer through reply objects. When a server dies, `init` ends the calls still waiting on it with `Closed` through the originals it keeps; the `pc` rewrite (ADR-21) and `abi::Waiting` are gone. A program that serves asks for its reply objects (`init::REPLIES`).
- Kernel patches 4 and 5 are gone. `devices`' timer thread (`crates/usertimer`) replaces the user timer: a 10 ms sleep wakes after 10.8 ms on VirtualBox and 12.6 ms on HVF (patch 5: 14–22 ms). No periodic tick: an idle seOS costs the Mac 0.00 % of a core.
- `init::WAIT` with `ANY_CHILD` takes a timeout. `svcmgr`'s backoffs no longer hold other restarts, and a service held back when `svcmgr` ends is started by the next one.
- Tests: with a program spinning forever, keys echo within 16 ms and pings to the gateway take at most 1 ms (`Step::Echo`, `Step::PingMax`).
- `bench`: one IPC round trip (`read_0_ns`) 252 → 364 ns; throughput unchanged.

### The spike, and `svcmgr`

- `svcmgr` (ADR-46) replaces `svcd`: the restart policy of the system services and the daemons. `init` keeps the mechanism (`init::SVC_SET`, `init::SVCMGR_IMAGE`), starts `svcmgr` after `login` and again a second after it ends; the new one takes over the services and daemons, which keep running.
- the spike (ADR-45): proven aarch64 configurations are EL2-only and not `qemu-arm-virt`; MCS on AArch64 not yet proven; no SMMUv3 in seL4; no EL2 under HVF on M1; MCS can replace patch 5; Kani.
- `budget`: `root_task_loc` and `tcb_loc`, reported.
- `bench`: the plugin benchmark runs after `time run hello.wasm`, which it had warmed (`wasm_start_us` is a cold start again); `poll_wake_us` is the median of ten wakes a boot.
- The plugin SDK (`examples/wasm-netfilter/netfilter`) reads ports after IPv6 extension headers; host tests.

### Packet-filter plugins in WebAssembly

- Packet-filter plugins in WebAssembly (ADR-44): `fw plugin load [--fail closed] plugin.wasm [config]`, `fw plugin unload`, `fw plugin list`. A plugin sees each frame's first 128 bytes, in and out, and passes, drops or marks it; it runs in its own process on `wasmi`, or on `aot` when a signed `.aot` is beside it. A plugin that crashes, loops or takes over 100 ms costs its default (pass, or drop with `--fail closed`); the network goes on. Examples: `block` (CIDR lists), `ratelimit`, `count` (`examples/wasm-netfilter`, `/usr/share/wasm/netfilter`).
- `bench`: `net_tcp_plugin_{wasmi,aot}_mbps` and `net_plugin_slowdown_*_pct` (budget 30 % for `aot`): about 6 % slower with `count`.
- Components' outgoing `wasi:http` requests may use `https://` (`crates/tls`: Mozilla's roots, plus `/etc/ssl/ca.pem` when root owns it). An untrusted certificate is `TLS-certificate-error`. `/bin/aot` is about 2 MiB.
- `bench`: `tls_connect_us` is the fastest of three handshakes a boot (one varied from 1.8 to 23 ms with the same code). `budget.json` holds the new sizes.

### WASI Preview 2 components

- Components built for WASI 0.2 (`wasm32-wasip2`) run on `/bin/aot` (ADR-43): `wasi:cli`, `wasi:io`, `wasi:clocks`, `wasi:random`, `wasi:filesystem`, `wasi:sockets` (TCP, UDP, name lookup) and `wasi:http`. `run app.wasm` sees a component and hands it to `/bin/aot`; `cargo xtask aot` compiles and signs components as modules.
- A component exporting `wasi:http/incoming-handler` is served on the port of its `listen tcp` rule, each request in a new instance with its own limits. Outgoing requests (`http://`) go where `connect tcp` rules allow. Example: `examples/wasm-http` (`/usr/share/wasm/examples/hello_http.wasm`).
- Files and sockets of a component are Preview 1's own: the same directories given, path checks and `net` rules. New rules for UDP: `listen udp PORT`, `connect udp HOST:PORT`. A name may be looked up when a `connect` rule names it.
- The official `wasi-testsuite`'s Rust tests, built as components: 46 of 46 pass (`tests/wasi-testsuite-p2`).
- `init` has `exec` (`Command::exec`): `run` replaces itself with `/bin/aot` for a compiled module (about 1.3 MB less per module); the process is then named `aot`. `Command::tied` is gone.
- `demo-edge` serves an HTTP component to the Mac.
- `bench`: `fs_read_mbps` reads the 8 MiB file four times (one read took 4 ms; the host's state moved it by 8 %, the file's blocks being identical); the firewall's slowdown is the faster of two downloads each way.
- Budgets: `/bin/aot` 4 MiB (was 1), `/bin` 8 MiB (was 5).
- Fixed: a component's file opened with a sync flag lost it (found by `wasi-testsuite`'s `path_filestat`).
- Fixed: with `exec`, a module's stdin from a pipe or a file hung (`fs` forgot the stdin token when the program replaced ended); found by `demo-edge`.

### A second engine, for signed modules compiled ahead of time

- `run --engine aot app.wasm`, `engine = "aot"` in a manifest, or `run app.aot`: the module runs compiled ahead of time on Wasmtime 51 (`/bin/aot`, ADR-42), about 6 times faster than on `wasmi` for computation. `wasmi` stays the default. Both engines share one WASI layer (calls, rights, limits, exit codes).
- `cargo xtask aot app.wasm` compiles and signs (Ed25519) a module on the build machine. `init` checks the signature against `/etc/aot-keys` (root's) before it maps a byte executable, and that memory can never be written again (new `init::CODE` and `CODE_SEAL`). Unsigned, changed, padded or foreign files are refused, never run on `wasmi` instead.
- A process can be started tied to its parent (`Command::tied`): `init` ends it when the parent ends, so `kill run` ends a module on `/bin/aot` too.
- `cargo xtask fuzz-engines`: random valid modules (`wasm-smith`) on both engines, outputs compared on the device. New command `cmp`.
- `test`, `wasi-test` and `demo-edge` run the WebAssembly checks on both engines; `wasi-testsuite` passes 81/81 on each. `sectest` checks forged and changed code, unsigned bytes, writing sealed code and running unsealed code.
- `bench`: `aot_cpu_ratio_*` (budget: at most 2.5 times native code). `budget`: `aot_bytes` (1 MB). Test disks are 320 MiB.
- Fixed (found by the engine fuzzing): a module whose start function called `proc_exit` ended with 1 and an empty message instead of its own code.
- Fixed: ext2 looked for a free block from the start of the bitmap, one bit at a time, for every block: writing slowed as the disk filled (35 % on the test disk). It now starts after the last block taken and skips full bytes.
- Fixed: `run --engine aot ... &` took the console from the shell.
- Fixed (found by the engine fuzzing, patched in `vendor/wasmi_ir` until a Wasmi release has it): `wasmi` 2.0.2 decoded `v128.store8_lane`/`store16_lane` 4 bytes off when the offset was 64 KiB or more. `/bin/wasm` panicked, or worse.

### CPU benchmarks, and a Wasmtime spike

- CPU benchmarks (`crates/cpubench`): SHA-256 over 64 MiB, JSON, LZ compression, and CoreMark's workloads ported to Rust. The same source builds the native command `cpubench` and the module `cpu.wasm`. `cargo xtask bench` runs both, checks that the checksums match, and records `cpu_<kernel>_<engine>_us` and `wasm_cpu_ratio_<kernel>_pct`. `wasmi` is 7 to 14 times slower than native code (9.6 times on average).
- Spike: Wasmtime 51 without std runs on seOS, with modules compiled on the host (`spikes/`, `cargo xtask aot-spike`). They run 1.27 times slower than native code, 1.52 times with fuel. The crash suite gives `/bin/wasm`'s exit codes. Whether AOT goes into the system is the maintainer's decision.

### Links (ADR-41)

- Symbolic and hard links, for WebAssembly modules: `path_symlink`, `path_link`, `path_readlink`, and `LOOKUPFLAGS_SYMLINK_FOLLOW` in `path_open` and the `path_filestat_*` calls. `/bin/wasm` follows links one name at a time inside the directory a path starts from (`sandbox::follow`): a target pointing out, an absolute one or more than 40 links fail.
- `fs` keeps links on the disk (ext2, as Linux writes them) and in `/tmp`, and follows none, for any program: a path through one fails with the new status `Loop`. New requests `SYMLINK`, `LINK`, `READLINK`, the open flag `LINK`, and the link count in `stat`. A hard link: never a directory, only of the caller's own files or of plain files it may read and write (Linux's `protected_hardlinks`).
- `wasi-testsuite`: all 72 pass; the 7 earlier exceptions are gone, and the 9 link tests also run in `/tmp`. `escape.wasm` tries links out of its box.
- Fixed: `fs` read a symbolic link's inode as file data: a short link's target bytes were taken for block numbers (reading one read other disk blocks; removing one would have freed them).
- `ls -l` marks links with `l`.

### All of WASI Preview 1, checked by the official tests

- All 46 calls of WASI Preview 1 (ADR-40): positional reads and writes, `rename`, sizes and times (with nanoseconds), `fsync`, renumbering, append and non-blocking flags, `poll_oneoff` on stdin and sockets, `sched_yield`, `clock_res_get`. Links answer `ENOTSUP` (seOS has none).
- The official `wasi-testsuite` (72 tests in Rust, C and AssemblyScript) runs in `cargo xtask test` and the new `cargo xtask wasi-test`: 65 pass; the 7 others need links.
- Software built for `wasm32-wasip1` runs unchanged: SQLite 3.54.1 (100,000 rows; a write killed half-way rolls back), QuickJS-ng 0.18.0, ripgrep 16.0.0. `xtask` builds them from their released sources.
- SIMD on; a module may have 4,000 functions per MiB of its memory, up to 100,000 (it was 10,000).
- Fixed: `wasmi`'s tail-call dispatch grew the native stack as a module ran; long runs overflowed it. Its handlers now pass control by `become` (Rust's guaranteed tail calls, on our nightly toolchain): flat stack, and computation as fast as before (the portable loop dispatch, also tried, was 3.2 times slower).
- Programs start faster, though `/bin/wasm` grew by 380 KB with SIMD: a starting program's image buffer over 1 MiB comes in 2 MiB pages, an image's frames are made 256 at a time, and `fs` reads ahead up to 512 KiB on sequential reads (it chose the blocks to replace one pass per block). `wasm_start_us` 8.0 ms (8.7 ms), `fs_read_mbps` 2,814 (631).
- `fs`: a file's size can be set to any value, times set with nanoseconds (kept in ext2's large inodes), append mode switched on an open file (every write at the end, as POSIX), inode numbers in `stat`; `rename` replaces a file or an empty directory, as POSIX.
- The merge gates run on the headless build; the desktop is frozen (`CONTRIBUTING.md`).
- Fixed: `xtask`'s version was still 0.2.0 after the 0.3.0 release (a release built from it would have been named `os-0.2.0`).

## 0.3.0

### Resource limits, the crash demo, open source

Version 0.3.0, "edge preview": WebAssembly modules with files, network and limits, isolated twice (the sandbox and a seL4 process each), and seOS open source under MIT.


- Programs get memory as they grow (ADR-39): no fixed 16 MiB limit any more, no overcommit, no swap, no OOM killer. They never take the reserve kept for `init` and the services, and never more than their share: a program a quarter of the programs' RAM, a user other than root half, and the last eighth stays for daemons such as `sshd`. Kani proves the rule (`cargo xtask check`). Heaps give memory back (`SHRINK`).
- The servers' tables are shared the same way: `fs`'s open files and shared tokens (a quarter per program), `net`'s sockets and TCP buffers (half per program). A program that grabs everything it may cannot lock others out: a new SSH session still logs in and works.
- WebAssembly modules: memory (`memory_mib` in the manifest, `run --memory`, 16 MiB by default, up to 1 GiB) and CPU (`wasmi` fuel in bursts, `--fuel`); `wasm` runs below `sshd` and the services.
- `crash.wasm` (out-of-bounds, stack overflow, allocation to exhaustion, endless loops), ten modules at once, and `cargo xtask demo-edge`: modules in Rust, C and Go beside a WebAssembly web server, while `crash.wasm` traps and loops.
- `free` shows what programs may still take, `init`'s free capability slots, and heap pieces mapped in 4 KiB pages for want of a free 2 MiB block.
- Headless builds keep `net`'s 52 TCP buffers (they had 20).
- `bench`: `alloc_32mib_ms` and `grow_2mib_us`. `init` has 32,768 capability slots; its RAM budget is 2.5 MiB (it was 2 MiB).
- seOS is open source under the MIT license (`LICENSE`, `LICENSING.md`); contributions are signed off under the Developer Certificate of Origin (`CONTRIBUTING.md`). `cargo xtask licenses` checks every dependency's license.

### Networking for WebAssembly

- Modules use TCP sockets (ADR-38): WASI's `sock_accept`, `sock_recv`, `sock_send` and `sock_shutdown`, plus seOS's own `listen` and `connect` (import module `seos`). WASI Preview 1 has no call that opens a socket. Rust's `TcpListener` and `TcpStream` work on the descriptor they return.
- A module has no network unless its manifest gives it (`net = ["listen tcp 8080", "connect tcp *:443"]`) or `run --net` does. Otherwise opening a socket fails with `EACCES`. The firewall still applies.
- `examples/wasm`: a web server, an HTTP hit counter, `wc` and `grep` in Rust, with a build guide. They are on the disk in `/usr/share/wasm/examples`. `run /usr/share/wasm/examples/web.wasm &` serves the Mac's browser at http://localhost:8080.
- `bench` measures the WebAssembly web server (`wasm_http_mbps`, with no budget).

### Files, manifests and WebAssembly daemons

- Modules read and write files in the directories they are given (`run --dir /data:/ app.wasm`; ADR-37). Nothing leads out: `..`, absolute paths, symbolic links (seOS follows none) and made-up descriptors all fail. They can also sleep and read stdin.
- A manifest beside the module (`app.toml`: `dirs`, `env`, `memory_mib`) says what it is given; `run` gives exactly that.
- A module runs as a daemon from `/etc/services` (`binary = /bin/wasm`); `svcd` starts it again when it traps.
- Fixed: a file removed while another process had it open was freed at once; a later write through the open handle leaked a disk block or could land in another file. Files removed while open are now kept until their last handle closes, as POSIX has it.
- Fixed: building the disk followed a symbolic link out of its tree into the Mac's `/etc` (nothing there changed).
- The user guide's login and desktop screenshots are new (English UI).

### WebAssembly modules

- `run app.wasm [args]` (also `wasm`): a WebAssembly module in a process of its own, with the `wasmi` interpreter (ADR-36). The module's exit code is the command's; a trap ends only the command (code 134). It works in the console, Terminal windows, pipes and SSH sessions.
- WASI Preview 1, the core: output to stdout and stderr, arguments, environment, clocks, random bytes, exit. Other calls answer `ENOSYS`; the module goes on.
- On the desktop, File Manager runs a `.wasm` file in a Terminal window; `terminal <command line>` opens a Terminal window running a command, its output and exit code kept in view.
- Untrusted modules: wasmi's strict limits, and a section's entry count checked against its size before loading (the fuzzer found an 86-byte section that made the loader ask for 44 MB). Memory up to 16 MiB a module.
- Test modules in Rust (`tests/wasm`, `wasm32-wasip1`) in `/usr/share/wasm`; `cargo xtask fuzz wasm`; `bench` measures `wasm_start_us` (6.4 ms).
- Tests: steps that need the Internet try again when the Mac's own network was down meanwhile (and only then).
- Also since `cargo xtask run` keeps its own disk (`target/qemu/my-disk.img`), apart from the tests'; `cargo xtask vbox-mine` makes a VirtualBox VM of your own; a power cut test.

### The network card's driver as its own process

Open risks:
- RAM at boot 22.6 → 20.5 MiB: the xHCI driver's DMA region 2 MiB → 512 KiB (it uses 64 KiB); a network card's virtio region 512 → 256 KiB.
- A window over 1 MiB is made of 2 MiB large pages: 2 of `init`'s CSlots instead of about 770.
- Without a global IPv6 address, names resolve to IPv4 addresses first: connections on QEMU in 32–90 ms instead of about 550.
- `cargo xtask repeat <n> '<command line>'`: one boot, the command n times, failures counted. A failed test step says whether the Mac reached example.com; VirtualBox sessions keep `VBox.log`.

- `nic` (ADR-35): the virtio-net driver runs as its own process, one per card (`nic0`... in `svc list`, `[nic]` in `services.conf`). Frames go through shared rings; `net` keeps TCP/IP, the firewall, `capture` and loopback.
- A crashed or restarted `nic` comes back without breaking connections: a 48 MiB `scp` through `svc restart nic0` arrives whole, the SSH sessions stay open.
- virtio-mmio cards (QEMU `virt`) as well as PCI: `init` finds them in the DTB; `virtio_net::Bus` drives both.
- Several cards: eth0, eth1... each with its own DHCP address; a packet leaves on the card whose network holds its destination. `ip addr` and `ip link` list them. QEMU's tests run two cards (eth1 on virtio-mmio, SSH at the host's port 2223).
- TCP through NAT: 84 MB/s (88).
- Fixed:
  - `net`'s TCP buffers on the heap cost `init` about 400 CSlots, and a fourth desktop window could not open: they come from scratch memory again (one large page). `init` reports running out of CSlots as `NoMemory` and logs why a surface failed;
  - VirtualBox downloads were slower while `nic` ran above `net`'s priority: it now runs at the same priority;
  - `svc` listed at most 8 services.
- `net` logs why a DNS lookup found nothing (an empty answer or no answer in time); the test's host server logs its connections.

## 0.2.0

### Headless, less RAM, virtio-rng

Version 0.2.0: SSH and a headless build for edge devices.

- A headless build (`--headless` for `build`, `run`, `test`, `vbox-test`, `image`; ADR-34): no screen, desktop or USB, a serial console and SSH. Idle with `sshd` and a shell: 6.7 MiB of RAM (budget 12 MB). `sshd` listens 32 ms after the machine starts (budget 1 s).
- `login`, `sudo`, `passwd` and `sshd` give Argon2's 8 MiB back after each password check (`init::SCRATCH`, `libos::Scratch`). `login` after a login: 380 KiB, was 8.6 MiB.
- `DMA_ALLOC` of 1 MiB or less uses small pages, so smaller regions cost less. The headless build passes `dma_kib=512` to `fs` (a 488 KiB cache) and `tcp_buffers=20` to `net` (a 1 MiB region).
- `devices` mixes 64 bytes from a virtio-rng into its random pool when the machine has one (QEMU `-device virtio-rng-pci`, which `run` and `test` add).
- `budget` measures `ram_headless_bytes` and `sshd_ready_us`.
- Fixed in `net` (found by `vbox-test --headless`; ADR-34):
  - a listener left with no socket refused every connection for good: listeners are topped up whenever a buffer is free, and take an orphaned closing socket's buffer when none is;
  - sockets in CLOSING or LAST-ACK waited 10 s for ACKs that VirtualBox's NAT never sends: now at most 2 s;
  - a request after a quiet spell found no free buffer though some could be freed: closing sockets are reaped before each request.
- `net` says `net: no free TCP buffer (…)` with the states holding them, at most every 10 s.
- Tests: `df`'s table is waited for before the next command (its echo could land inside the table).

### Copying files over SSH

- `scp` and `sftp` from the Mac.
  - `sshd` runs `sftp-server` (SFTP v3) as the user who logged in, so permissions apply.
  - Measured: 48 MiB up at 24–25 MB/s, down at 23–24 MB/s; the checksums match.
- `ssh-keygen -t ed25519` makes OpenSSH key files; `ssh-keygen -l` prints a fingerprint.
- `/tmp` holds 2 MiB by default (`tmp_kib=` in `/etc/fs`); `fs`'s memory budget is 8 MiB.
- Pipes hold 64 KiB.
- `net` sends frames without waiting for the card after each one (`VirtIONetRaw`): TCP through NAT 65 → 86 MB/s, SFTP downloads 18 → 24 MB/s.
- `libos::fs::File::open_flags`.
- Fixed:
  - every password check after `sshd`'s first failed: Argon2's 8 MiB was allocated anew each time;
  - SSH channels used 1000-byte windows (third `sunset` patch);
  - `init`'s spawn/exit leak self-test counted memory another server took meanwhile as a leak.
- `test` and `vbox-test` give the demo session 10 minutes (was 120 s, which the SFTP steps passed); a timeout names the limit.
- Tests: SFTP up and down, `sftp -b`, permissions by user, the `/tmp` limit, the host reading seOS's key, garbage to the SFTP subsystem. `ssh`/`scp`/`sftp` in tests are stopped after 180 s.

### Pseudo-terminals and `sshd`

- `sshd` (ADR-33) is a daemon on port 22, using `sunset` with RustCrypto.
  - Logins by password (Argon2id) or by ed25519 key (`~/.ssh/authorized_keys`).
  - Every session gets a pseudo-terminal: Ctrl+C, `edit`, line editing.
  - `ssh host cmd` gets the command's exit status.
  - 3 failed tries end the connection; attempts are in the system log.
  - Host key in `/etc/ssh`.
  - QEMU and VirtualBox forward host port 2222.
- Pseudo-terminals in `ui` (`PTY_*`), `libos::pty`, and `poll` on a master.
- `shell -c 'line'`.
- `sunset` is patched (`vendor/sunset`, `docs/deps.md`): it dropped a command's output after the client's EOF, and could not send an exit status.
- Crate `accounts`, shared by `login` and `sshd`.
- `cargo xtask fuzz-ssh <secs>`, and `cargo xtask run --platform vbox --selftest`.
- Fixed:
  - VirtualBox showed `link down` (its link status is valid only once the card is set up);
  - `df` printed the number of 4 KiB blocks as KiB;
  - latency METRIC lines appeared on the console of normal builds;
  - System Info showed an old version;
  - `sshd` kept running after `net` restarted, with a dead listener.
- Budgets: 32 dependencies; no limit on lines of code.

### Firewall, HTTPS server, daemons

- The firewall (ADR-32):
  - `/etc/firewall` has defaults per direction and `allow|deny = in|out proto [port] [from|to net] [uid]` rules;
  - new inbound connections are blocked by default, except 80, 8443, mDNS and ping;
  - answers to what we sent, DHCP, ICMP errors, NDP and loopback always pass;
  - `out` rules are checked per call and can name a user (`NotPermitted`);
  - blocked packets are logged, at most 10 lines in 10 s;
  - `fw list|reload|allow|deny` manages it.
- `httpd` is its own program `/bin/httpd`, with `--tls`: HTTPS on 8443 with a self-signed ECDSA P-256 certificate it makes at the first start (`/etc/ssl/httpd.pem`, key `/etc/ssl/httpd.key` root only). New crates `x509` (the DER encoder) and `firewall`; the `tls` crate gains its server side.
- Daemons:
  - `/sbin/svcd` (started by the login screen at boot) runs the `[daemon …]` blocks of `/etc/services` and starts them again when they end (backoff, the 5th end in a minute stops it);
  - their output goes to `/var/log/<name>.log`;
  - `httpd --tls` is one by default;
  - `svc list` shows them;
  - `init::WAIT` takes `ANY_CHILD`.
- `kill` takes a program name.
- The whole user interface is in English: the login screen, taskbar, power menu, Text Editor, File Manager, System Info, Paint and dialogs. The login screen thanks the seL4 developers.
- Fixed: on VirtualBox, `ifconfig` said `link down`; the card has no link status (VIRTIO_NET_F_STATUS), and the link is now taken as up.
- Fixed: `svcd` printed a killed daemon's status as a raw number.

### Diagnostics, `fetch` like `curl`

- New commands: `dig` (DNS straight to a server), `traceroute` (UDP or ICMP, `-6`), `capture` (root; pcap files `tcpdump -r` reads), `netperf` (TCP and UDP speed, loss, jitter).
- `fetch`: `-X`, `-d data|@file`, `-H`, `-I`, `-C -` (resume with `Range`), `http_proxy`/`https_proxy` (`CONNECT`), up to 20 redirects.
- `net`: `DNS_SERVERS`, `TRACE`, `CAPTURE`, `CAPTURE_READ`; the `tls` crate's `TlsStream::over` (TLS over a connection already made).

### Network configuration

- `ip addr|link|route|neigh`, `ip addr|route add|del`; `hostname`.
- `/etc/hosts`; `/etc/resolver` (nameservers, search domains, timeout); a resolver cache that keeps answers for their TTL and follows CNAMEs (crate `dns`).
- mDNS: `<hostname>.local` answers on the network; `.local` names are asked by mDNS.
- DHCP: MTU, NTP servers and domain read, the host name sent; pulling and plugging the cable starts DHCP again.
- The clock is synced every hour, slewed (0.5 ms a second) when it is at most 0.5 s off.

### IPv6

- IPv6 beside IPv4: link-local, SLAAC, `::1`, DNS from routers (RDNSS), AAAA, happy eyeballs (RFC 8305) for every connection by name; `ifconfig` shows `inet6` (ADR-31).
- `ping -6`, `-s`, `-t`; seOS answers pings.
- IPv4 fragments sent and received (UDP datagrams up to 8 KB); IPv6 fragments received.
- UDP reports "port unreachable" as `Refused`.
- `fetch` takes IPv6 addresses in URLs; `fetch -v` shows the address it connected to.
- Fixed: data arriving through loopback could wait for the next network event (up to the call's timeout); the first packet to a new loopback address waited a second.
- `cargo xtask run --fresh`: a new disk first.

### The socket API, `poll`, loopback

- `libos::poll`: wait for several sockets, pipes and stdin at once, with a timeout, without polling (ADR-30). Non-blocking sockets.
- Loopback: `127.0.0.1` and `localhost` (and the machine's own address) reach this machine.
- Sockets take `SocketAddr` (IPv6-ready); `local_addr`, `peer_addr`, `shutdown`, `set_nodelay`, `set_keepalive`.
- New commands: `nc` (TCP/UDP client and server), `ss` (open sockets).
- Ctrl+D on an empty console line ends input.
- The shell runs `cmd &` in the background.

### HTTPS

- `fetch https://…`: TLS 1.3 and 1.2 (rustls with ring), with the server's certificate checked against Mozilla's trusted authorities; `--cacert` adds a CA, nothing skips the check. `fetch` is now its own program, `/bin/fetch` (ADR-29).
- The clock: `net` sets it once by SNTP after the network is up (`time.cloudflare.com`, `pool.ntp.org`, `time.google.com` in turn; `ntp =` in `/etc/network`). `date` shows its source; root sets it with `date -s`.
- `crates/tls`: TLS for programs.
- Fixed: `fs` gave file times from its own start, not the clock's; a restart of `devices` lost a clock set since boot.

## 0.1.0 — the first version

The first release, for VirtualBox 7.2+ on Apple Silicon Macs, as one OVA file.

- the build (`cargo xtask`), seL4 booting on QEMU and VirtualBox ARM.
- the resource manager (`init`): memory, capability slots, the device tree.
- processes and threads, ELF programs, faults that end only the faulting process.
- IPC with handles, the runtime (`libos`), the console (`ui`).
- the shell, power off and restart, the power button.
- PCIe, the NVMe disk, ext2, a two-partition boot disk (UEFI).
- programs on the disk, pipes and redirection, coreutils, the editor.
- users, login, permissions, capability isolation, the service manager.
- networking: DHCP, DNS, TCP/UDP sockets, ping, fetch, httpd (text mode).
- USB: xHCI, keyboard and tablet.
- the screen (`ramfb`), compositor, graphical console with Vietnamese text.
- the desktop: login screen, windows, taskbar, Terminal, Text Editor, File Manager, System Info.
- stability, the OVA, measurements, documentation.

### Fixed

- seOS starts on a VM whose serial port is off (VirtualBox then has no PL011 and moves the RTC, GPIO and PCIe interrupts; ADR-27).
- The VM no longer waits 5 seconds in the firmware's boot menu (the OVA's UEFI variables set the timeout to 0).
- `/tmp`: after a file there was deleted, later writes to `/tmp` could fail with "no space" (its space count went below zero). Found by the stress test.
- The port forward for `httpd` listens on the Mac's 127.0.0.1 only.
- A request shorter than its three words was not refused: the server read words left over from an earlier message (possibly another program's), and the call could wait forever. Such requests now get `BadRequest`. Found by the fuzz test.
- Only the session `login` starts may take the desktop; before, any program of the user could, if it asked before `/bin/session` did.
- The kernel ticks every 10 ms instead of 2 ms: the idle VM costs the Mac 5 % of a core instead of 8 %, most of the rest being VirtualBox redrawing its ramfb screen (ADR-28).
- A program can no longer flood the system log through its faults or refused requests: at most 20 such lines a second, the rest counted.
