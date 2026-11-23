# seL4 kernel configuration: the only place kernel options are set (`cmake -C`).
# One kernel config for both targets (ADR-16): QEMU virt uses the DTB QEMU dumps, VirtualBox
# passes `-DKernelCustomDTS=kernel/vbox-arm.dts` (added by xtask for `--platform vbox`).
set(KernelPlatform qemu-arm-virt CACHE STRING "")
set(KernelSel4Arch aarch64 CACHE STRING "")
# EL1 kernel: Hypervisor.framework on Apple silicon gives guests no EL2 (ADR-7).
set(KernelArmHypervisorSupport OFF CACHE BOOL "")
set(QEMU_GIC_VERSION 3 CACHE STRING "")
# Must match the RAM given to QEMU (xtask QEMU_MEM_MIB): the kernel's memory map comes from this DTB.
set(QEMU_MEMORY 256 CACHE STRING "")
set(KernelVerificationBuild OFF CACHE BOOL "")
# No kernel printing: the PL011 belongs to ui (console input and output). init prints
# through ui; kernel fault messages are replaced by init's own fault reports.
set(KernelPrinting OFF CACHE BOOL "")
set(KernelMaxNumNodes 1 CACHE STRING "")
set(KernelFastpath ON CACHE BOOL "")
# A 10 ms tick (seL4's default is 2 ms): each tick wakes the VM, and at 500 a second an idle
# seOS cost the Mac 8 % of a core on VirtualBox (budget 2 %). One tick per time slice
# keeps round-robin at 10 ms as before; one-shot timers (patch 5) fire on ticks, so 10 ms steps.
set(KernelTimerTickMS 10 CACHE STRING "")
set(KernelTimeSlice 1 CACHE STRING "")
# ADR-39: 32,768 slots for init (every frame a program maps takes one; ten
# WebAssembly modules filled 16,384). init's Meta stays 512 KiB at 16 bytes a slot.
set(KernelRootCNodeSizeBits 15 CACHE STRING "")
# User-mode reads of CNTVCT_EL0 for `now()` and boot timing (bench).
set(KernelArmExportVCNTUser ON CACHE BOOL "")
# Boot image: seL4_tools elfloader. ELF for QEMU `-kernel`; xtask switches to EFI for VirtualBox.
set(ElfloaderImage elf CACHE STRING "")
# Options added by kernel/patches (ADR-17), needed on Hypervisor.framework guests (VirtualBox, QEMU+HVF):
# VirtualBox's GIC has no ICC_DIR_EL1, and Apple M1 guests have 8-bit ASIDs (at most 255 VSpaces).
set(KernelArmGicV3CombinedEOI ON CACHE BOOL "")
set(KernelArmASID8Bit ON CACHE BOOL "")
# The counter runs at 24 MHz on Hypervisor.framework and 62.5 MHz on QEMU TCG: take the kernel
# tick from CNTFRQ at boot instead of qemu-arm-virt's fixed 62.5 MHz (patch 4, ADR-17).
set(KernelArmTimerFreqFromCNTFRQ ON CACHE BOOL "")
# User-level one-shot sleep on the shared virtual timer (patch 5, ADR-17); VirtualBox has no
# user-accessible timer, so devices registers a deadline + notification with the kernel.
set(KernelArmUserTimer ON CACHE BOOL "")
# Power off and reset (PSCI SYSTEM_OFF/SYSTEM_RESET) through seL4's SMC cap, given only to
# devices. Both VMs reach PSCI with HVC, so the call issues HVC (patch 6, ADR-20).
set(KernelAllowSMCCalls ON CACHE BOOL "")
set(KernelArmSMCConduitHVC ON CACHE BOOL "")
