# ADR-15: Development boot path and build toolchain

**Status:** Superseded by [ADR-15 (aarch64 boot)](0015-boot-elfloader.md) (ARM), together with ADR-7.

## Context
The development machine is an Apple M1 without GRUB. QEMU's multiboot loader only accepts ELF32.

## Decision
For development and tests, QEMU boots with `-kernel kernel32.elf -initrd init.elf` (kernel converted to ELF32 with `objcopy`, as rust-sel4 does). The GRUB2 multiboot2 ISO (`xtask iso`) is only for VirtualBox. Cross compiler: `x86_64-linux-gnu-` or `x86_64-elf-` (Homebrew), detected automatically. Python build dependencies live in `.venv`, installed from PyPI.

## Rejected alternatives
Docker for every step: slow on M1, and the daemon is not always running. GRUB for development too: more tools, slower dev loop.

## Consequences
The VirtualBox boot path (GRUB multiboot2) is not verified yet; it is checked later.

## Effect on simplicity, resources and speed
Fast dev loop: the boot test passes in 0.5 s on QEMU TCG.
