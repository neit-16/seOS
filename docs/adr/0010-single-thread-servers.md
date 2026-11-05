# ADR-10: Single-threaded servers with one event loop

**Status:** Proposed.

## Context
Locks and async add complexity.

## Decision
Each server runs `seL4_ReplyRecv` on one endpoint, with IRQ notifications bound to its TCB.

## Rejected alternatives
Thread pools, async runtimes.

## Consequences
Long jobs must be split into steps.

## Effect on simplicity, resources and speed
No deadlocks, little memory, predictable latency.
