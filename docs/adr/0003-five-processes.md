# ADR-3: Five system processes, split by fault domain

**Status:** Proposed.

## Context
Without an IOMMU, moving a DMA-capable driver into its own process adds no real security.

## Decision
Only `init`, `devices`, `fs`, `net` and `ui`. Drivers are crates that run inside the process that uses them.

## Rejected alternatives
One process per driver: costs a VSpace, memory and an extra IPC hop.

## Consequences
A driver crash restarts its whole fault domain. Drivers can be split out again once an IOMMU is available.

## Effect on simplicity, resources and speed
Simplicity: few components. Resources: few VSpaces. Speed: each operation crosses at most one server.
