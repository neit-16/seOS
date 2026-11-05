# ADR-14: Fixed priorities

**Status:** Proposed.

## Context
Keyboard, mouse and screen must respond immediately.

## Decision
Order: `init` > `ui` > `devices` > `fs` > `net` > focused app > background apps.

## Rejected alternatives
A custom scheduler, MCS.

## Consequences
`ui` tells `init` which app has focus.

## Effect on simplicity, resources and speed
Responsive without scheduler code.
