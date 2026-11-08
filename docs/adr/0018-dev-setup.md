# ADR-18: Developer setup in three commands

**Status:** Accepted.

## Context
Ease of installation is the project's first priority, for developers too. earlier left the setup as a table of tools to install by hand, including a third-party tap, a keg-only GNU cpio and mtools.

## Decision
- `Brewfile` at the repository root lists every host tool, including rustup, the cross compiler tap, GNU cpio, mtools, QEMU and VirtualBox.
- `cargo xtask setup` checks each tool and prints the exact install command for every missing one, fetches the pinned seL4, seL4_tools and util_libs sources (shallow: only the pinned commit), applies `kernel/patches` and creates `.venv`.
- Errors from other commands that point at a missing tool suggest `cargo xtask setup`.
- New host tools must be added to `Brewfile`, `TOOLS` in xtask and the README in the same change.

## Rejected alternatives
- A shell install script: duplicates what Homebrew and xtask already do.
- Docker: slow on Apple silicon and cannot run VirtualBox.

## Consequences
- Homebrew's rustup is keg-only, so `cargo` may need one PATH line; the README gives it.
- Not yet tried on a brand-new macOS account. A clean copy of the repository (no fetched sources, no `.venv`, no build) went from `cargo xtask setup` to a passing `cargo xtask test` in about 1.5 minutes, which caught a missing Python dependency (`typing_extensions`).

## Effect on simplicity, resources and speed
Shallow fetches: 24 MB of sources instead of the full histories.
