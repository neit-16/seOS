# ADR-7: x86_64 with a device set shared by VirtualBox and QEMU

**Status:** Superseded by [ADR-7 (aarch64)](0007-aarch64-virtualbox-arm.md) (ARM). The development machine is an Apple M1, where VirtualBox runs ARM guests only; x86_64 moved to later. The x86 code stays in git history (commits `6671466`, `e76d9a4`).

## Context
The first release must run on VirtualBox.

## Decision
Platform `pc99`, `x86_64`. Kernel options live in `kernel/config.cmake`, following rust-sel4's x86_64 CI: `KernelFSGSBase=msr`, `KernelSupportPCID=OFF`, `KernelIOMMU=OFF`, `KernelFPU=FXSAVE`. QEMU CPU: `Nehalem,-vme,+pdpe1gb,-xsave,-xsaveopt,-xsavec,-fsgsbase,-invpcid,+syscall,+lm,enforce`.

## Rejected alternatives
ARM64: VirtualBox has no matching seL4 platform.

## Consequences
Must be verified on real VirtualBox.

## Effect on simplicity, resources and speed
A minimal CPU model should run on many hosts.
