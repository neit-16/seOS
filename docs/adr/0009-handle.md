# ADR-9: Handles with five common operations

**Status:** Proposed.

## Context
We need one API for every resource.

## Decision
`read`, `write`, `stat`, `control`, `close`; `open` is per server.

## Rejected alternatives
A separate API per server.

## Consequences
Type-specific commands go through `control`.

## Effect on simplicity, resources and speed
Small `libos`, servers look alike.
