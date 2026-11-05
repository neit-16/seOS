# ADR-13: IPC messages of at most 4 words, to take the fastpath

**Status:** Proposed.

## Context
aarch64 has `seL4_FastMessageRegisters = 4` (as x86_64 did), and `KernelFastpath=ON` is set in `kernel/config.cmake`.

## Decision
Handle-protocol messages are at most 4 words; data goes through shared memory.

## Rejected alternatives
Longer messages: slowpath.

## Consequences
Extra arguments go into shared memory. The round-trip benchmark moved to.

## Effect on simplicity, resources and speed
IPC always takes the fastest path.
