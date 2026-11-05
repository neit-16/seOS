# ADR-4: Apps use no_std + alloc + libos

**Status:** Proposed.

## Context
Porting Rust `std` is a lot of work and makes binaries larger.

## Decision
"System calls" are IPC to servers, wrapped in `libos`.

## Rejected alternatives
Port `std` or a POSIX layer: later.

## Consequences
Apps can only use crates that support `no_std`.

## Effect on simplicity, resources and speed
Small binaries, small API.
