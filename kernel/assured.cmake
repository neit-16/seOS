# The "assured" kernel (ADR-53): seL4 17.0.0 with no patch, configured as
# configs/AARCH64_MCS_verified.cmake (through include/AARCH64_verified_include.cmake), on QEMU's
# `virt` machine with EL2 (`virtualization=on`, TCG). Only the options seOS cannot run without
# differ from the verified ones; ADR-53 and docs/security/tcb.md list them.
include(${CMAKE_CURRENT_LIST_DIR}/config.cmake)

# --- As AARCH64_verified_include.cmake ---
set(KernelArmHypervisorSupport ON CACHE BOOL "" FORCE)
set(KernelVerificationBuild ON CACHE BOOL "" FORCE)
set(KernelMaxNumNodes "1" CACHE STRING "" FORCE)
set(KernelOptimisation "-O2" CACHE STRING "" FORCE)
set(KernelRetypeFanOutLimit "256" CACHE STRING "" FORCE)
set(KernelBenchmarks "none" CACHE STRING "" FORCE)
set(KernelDangerousCodeInjection OFF CACHE BOOL "" FORCE)
set(KernelFastpath ON CACHE BOOL "" FORCE)
set(KernelPrinting OFF CACHE BOOL "" FORCE)
set(KernelNumDomains 16 CACHE STRING "" FORCE)
set(KernelMaxNumBootinfoUntypedCaps 50 CACHE STRING "" FORCE)
set(KernelArmSMMU OFF CACHE BOOL "" FORCE)
set(KernelAllowSMCCalls ON CACHE BOOL "" FORCE)
set(KernelAArch64SErrorIgnore ON CACHE BOOL "" FORCE)
# --- As AARCH64_MCS_verified.cmake (besides its platform, tx2) ---
set(KernelIsMCS ON CACHE BOOL "" FORCE)
set(KernelStaticMaxPeriodUs "(60 * 60 * MS_IN_S * US_IN_MS)" CACHE STRING "" FORCE)

# --- The patches' options: gone with the patches (an unpatched kernel ignores them) ---
unset(KernelArmGicV3CombinedEOI CACHE)
unset(KernelArmASID8Bit CACHE)
unset(KernelArmSMCConduitHVC CACHE)

# With hypervisor support the platform keeps RAM's first 512 MiB for a guest VM
# (src/plat/qemu-arm-virt/overlay-reserve-vm-memory.dts): 512 + seOS's usual 256 MiB.
# Must match ASSURED_MIB in xtask.
set(QEMU_MEMORY 768 CACHE STRING "" FORCE)

# --- Kept from config.cmake, differing from the verified configuration (ADR-53) ---
# KernelPlatform qemu-arm-virt: no verified configuration exists for it.
# KernelRootCNodeSizeBits 15 (default 12): init's slots for every frame a program maps.
# KernelArmExportVCNTUser ON (default OFF): programs read the virtual counter for the time.
# KernelBootThreadTimeSlice 10 (default 5): init's round-robin slice.
