# ADR-12: No demand paging, swap or copy-on-write

**Status:** Proposed.

## Context
Paging makes behaviour hard to predict.

## Decision
Everything is mapped at spawn. Servers have fixed memory budgets.

## Rejected alternatives
Demand paging, swap.

## Consequences
RAM must hold everything that runs.

## Effect on simplicity, resources and speed
Simple and predictable.
