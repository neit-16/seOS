# ADR-16: VirtualBox as a device tree on an existing seL4 platform

**Status:** Verified.

## Context
seL4 has no platform for VirtualBox's ARMv8Virtual machine. Adding one means kernel code we would have to maintain.

## Decision
- Build the `qemu-arm-virt` platform with `KernelCustomDTS=kernel/vbox-arm.dts` for VirtualBox (`--platform vbox` in xtask). The kernel then takes RAM, GIC, timer and UART addresses from that file.
- `kernel/vbox-arm.dts` is VirtualBox's own DTB for the `vbox-create` VM, dumped with `VBoxManage setextradata <vm> VBoxInternal2/DumpDtb <file>`, plus a `chosen` node naming the console (PL011) and the kernel's devices (GIC, timer). VirtualBox provides no `chosen` node.
- `init` reads device addresses and IRQs from the DTB it gets in bootinfo, never from constants.
- Emulation quirks that cannot be detected at run time are described in that DTS with our own properties (`os,imsc-inverted` on the PL011, ADR-19).

## Rejected alternatives
A new seL4 platform directory: more kernel code than the three small patches of ADR-17.

## Consequences
- The DTS must be dumped again whenever the VM's device set changes; `vbox-create` and the OVA lock that device set.
- VirtualBox's UEFI does not hand a DTB to the elfloader ("No DTB passed in from boot loader"), so the kernel and `init` see our copy of the DTS, not the live one. Keep them identical.
- RAM starts at 0x0800_0000 on VirtualBox and 0x4000_0000 on QEMU; nothing in `init` depends on either.

## Effect on simplicity, resources and speed
No kernel platform code; one kernel config for both targets.
