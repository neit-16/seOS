# ADR-5: At most 20 dependencies, declared in one place

**Status:** Applied

## Context
Dependencies add complexity and size.

## Decision
Declare them in `[workspace.dependencies]` and record the reason in `docs/deps.md`. `xtask budget` checks both.

## Rejected alternatives
Let each crate declare its own: no control.

## Consequences
Adding a dependency means updating `docs/deps.md`.

## Effect on simplicity, resources and speed
Directly limits complexity and size.
