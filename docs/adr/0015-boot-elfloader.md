# ADR-15: Boot through seL4_tools' elfloader (ELF for QEMU, EFI for VirtualBox)

**Status:** Verified.

## Context
On ARM something must load the kernel, the DTB and `init` and enter the kernel. VirtualBox ARM only boots UEFI applications from disk.

## Decision
- seL4_tools' **elfloader** for both targets, built by the small CMake project `kernel/CMakeLists.txt` (kernel + libsel4 + libcpio + elfloader). Its CPIO archive holds the kernel, the DTB and `init`.
  - QEMU: `ElfloaderImage=elf`, booted with `-kernel` (no firmware, fastest dev loop).
  - VirtualBox: `ElfloaderImage=efi`, converted to `BOOTAA64.EFI` and put on a GPT disk with an EFI system partition (`cargo xtask image`; GPT written by xtask, FAT32 by mtools).
- libsel4 for the Rust crates comes from a standalone kernel build with the same `config.cmake` (seL4 installs headers only when it is the top-level project).
- Pinned sources, cloned by xtask: seL4 17.0.0, seL4_tools `6493e0c` (master at the 17.0.0 release), util_libs `ef49a39` (only libcpio).
- Host tools: `aarch64-linux-gnu-` (or `aarch64-elf-`) GCC, cmake, ninja, GNU cpio (macOS: `brew install cpio`; bsdcpio lacks `--append`), mtools, Python deps in `.venv` from PyPI (now including `libarchive-c`).

## Rejected alternatives
- rust-sel4's `sel4-kernel-loader`: no EFI image, so VirtualBox would still need the elfloader; one loader is simpler.
- `hdiutil` for the disk image: needs to attach a disk image, which macOS privacy settings blocked here.
- U-Boot or GRUB as an extra stage: one more component to build and pin.

## Consequences
- The kernel is built twice from one config (standalone for libsel4, inside the boot project); `xtask` reconfigures both when `kernel/` inputs change.
- QEMU's UEFI path (`-bios` with the same disk) is not wired up yet: the VirtualBox kernel carries VirtualBox's device tree, so QEMU would need its own EFI image.

## Effect on simplicity, resources and speed
Boot image (kernel + DTB + `init`, release) 406 KB. QEMU direct boot reaches `init` in 8 ms; VirtualBox spends about 6 s in its UEFI firmware first.
