# ADR-6: Identify clients by badge

**Status:** Proposed.

## Context
A server must know who is calling.

## Decision
Each handle is an endpoint cap with its own badge. Servers never trust an identity the client claims.

## Rejected alternatives
Clients send their own PID/uid: forgeable.

## Consequences
Init must mint badges when it hands out handles.

## Effect on simplicity, resources and speed
A badge lookup is cheap and needs no extra message.
