# Reference machine

Every **timing** in `bench.json` is measured on this machine, with hardware virtualization (QEMU + HVF, or VirtualBox). Timings under QEMU TCG emulation are not valid.

| Item | Value |
|---|---|
| Machine | Apple M1, 8 cores, 8 GB RAM |
| Host OS | macOS 15.5 (Darwin 24.5.0) |
| QEMU | 11.1.1, `-accel hvf -cpu host`, `virt,gic-version=3`, 256 MiB |
| VirtualBox | 7.2.22 r175245 (ARM guests through Hypervisor.framework) |
| Guest view | 24 MHz counter, 8-bit ASIDs, no EL2 (ADR-17) |

How to measure:
1. `cargo xtask bench 20`: QEMU with HVF, release build, median of 20 boots.
2. `cargo xtask vbox-test`: prints the `METRIC` lines from the VirtualBox serial log (debug `init`; the counter starts with the VM, so UEFI firmware time is included).

earlier (ARM) baseline:

| Metric | QEMU + HVF (release, median of 20) | VirtualBox (debug, one boot) |
|---|---|---|
| `boot_to_init_us` | 8,043 | 6,722,122 (about 6.7 s of UEFI firmware) |
| `init_ready_us` | 102,370 | 7,208,782 |
