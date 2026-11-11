# ADR-7: aarch64 on VirtualBox ARM and QEMU virt

**Status:** Verified.

## Context
The first release must run on VirtualBox, and the development machine is an Apple M1, where VirtualBox (7.2+) runs ARM guests only.

## Decision
- seL4 platform `qemu-arm-virt`, `aarch64`, kernel at **EL1** (`KernelArmHypervisorSupport=OFF`), GICv3, one core. Hypervisor.framework gives guests no EL2 on M1.
- One kernel configuration (`kernel/config.cmake`) for both targets; they differ only in the device tree (ADR-16).
- Hypervisor.framework guests need three kernel patches (ADR-17).
- QEMU for development: `-machine virt,gic-version=3 -m 256M`, with `-accel hvf -cpu host` on Apple silicon (KVM on aarch64 Linux), otherwise TCG with `-cpu cortex-a72`.
- VirtualBox VM: ARMv8Virtual, EFI, 1 GiB, 1 CPU, NVMe, virtio-net (NAT), xHCI with USB keyboard and tablet, QemuRamFB, UART 1 to a file (`cargo xtask vbox-create`).

## Rejected alternatives
- x86_64 first: this M1 cannot run x86 VirtualBox guests. Kept for later.
- QEMU/UTM only: drops the VirtualBox requirement (ADR-8).

## Consequences
- W^X is enforced by hardware: pages without X are mapped `ExecuteNever`.
- Timer frequency: `qemu-arm-virt` hard-codes 62.5 MHz, Hypervisor.framework guests count at 24 MHz (see ADR-17).
- Devices: no I/O ports; MMIO and GIC SPIs from the DTB (`init/src/dtb.rs`).
- Caches: data and instruction caches are not coherent on aarch64 in general, so `init` runs `seL4_ARM_Page_Unify_Instruction` on every code page it writes (Apple cores keep them coherent, which hid this earlier review).
- The target specs (`support/targets`) do not set `strict-align`: user space always runs with the MMU on and Normal memory allows unaligned access, so the compiler may use it (2% smaller code, measured).

## Effect on simplicity, resources and speed
HVF makes the Mac a valid speed reference: `init_ready` 0.10 s (release, median of 20) instead of seconds under TCG.
