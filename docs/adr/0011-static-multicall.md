# ADR-11: Static ELF, multi-call binaries, `#!` stubs

**Status:** Proposed.

## Context
Many small binaries cost disk space and load time.

## Decision
`/bin/core`, `/bin/desk`, `#!` stubs; `spawn` only, no `fork`.

## Rejected alternatives
Dynamic linking, `fork`.

## Consequences
Stubs are text files.

## Effect on simplicity, resources and speed
Less disk space, fast start-up.
