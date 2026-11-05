# ADR-2: Dynamic root task instead of Microkit

**Status:** Proposed.

## Context
Microkit fixes the set of protection domains at build time.

## Decision
`init` is a root task that manages resources itself and creates processes at run time.

## Rejected alternatives
Microkit, CAmkES: static configuration, cannot run arbitrary apps.

## Consequences
We write untyped/CSpace/VSpace management ourselves.

## Effect on simplicity, resources and speed
Simplicity: one model. Resources and speed: no intermediate layer.
