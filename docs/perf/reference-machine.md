# Reference machine

Every **timing** in `bench.json` is measured on this machine. Measurements on emulated QEMU (TCG, e.g. on an Apple M1) are not valid.

**Status:** no machine yet. This blocks closing it.

| Item | Value |
|---|---|
| CPU | _fill in when available_ |
| RAM | |
| Host OS | |
| VirtualBox | |
| QEMU (with KVM) | |

How to measure:
1. `cargo xtask bench 20`: QEMU with KVM.
2. `cargo xtask vbox-create`, then `VBoxManage startvm sel4-os --type headless`. Read the `METRIC` lines in `target/vbox-serial.log`.
