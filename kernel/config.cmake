# seL4 kernel configuration: the only place kernel options are set (`cmake -C`).
# Values follow rust-sel4's x86_64 pc99 CI config, which also runs on VirtualBox-class CPUs.
set(KernelPlatform pc99 CACHE STRING "")
set(KernelSel4Arch x86_64 CACHE STRING "")
set(KernelVerificationBuild OFF CACHE BOOL "")
set(KernelFSGSBase msr CACHE STRING "")
set(KernelSupportPCID OFF CACHE BOOL "")
# No IOMMU on VirtualBox (ADR-7).
set(KernelIOMMU OFF CACHE BOOL "")
set(KernelFPU FXSAVE CACHE STRING "")
set(KernelMaxNumNodes 1 CACHE STRING "")
set(KernelFastpath ON CACHE BOOL "")
set(KernelRootCNodeSizeBits 14 CACHE STRING "")
