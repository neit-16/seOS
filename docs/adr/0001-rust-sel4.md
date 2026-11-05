# ADR-1: Rust bindings: rust-sel4 v6.0.0 with seL4 17.0.0

**Status:** Verified.

## Context
We need Rust bindings for the seL4 API. The `../seL4` checkout in the workspace is 16.0.0-dev, while the latest rust-sel4 states support for seL4 17.0.0.

## Decision
Use the `sel4` and `sel4-root-task` crates from `github.com/seL4/rust-sel4` at tag `v6.0.0` (commit `c819c27b`). Pin the kernel to seL4 tag `17.0.0` (commit `62e345c2`), cloned by `xtask` into `kernel/seL4`. Pin the toolchain to `nightly-2026-08-21`, as `seL4/rust-root-task-demo` does.

## Rejected alternatives
Use `../seL4` 16.0.0-dev: no rust-sel4 release is known to support it. Write our own bindings: a lot of work and easy to get wrong.

## Consequences
Upgrading seL4 means upgrading rust-sel4 and the toolchain together. `../seL4` is reference material only.

## Effect on simplicity, resources and speed
Simplicity: reuse the official bindings. Resources: release `init` is 16.7 KB. Speed: the bindings issue syscalls directly.
