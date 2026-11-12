# ADR-11: Static ELF, multi-call binaries, `#!` stubs

**Status:** Accepted.

## Context
Many small binaries cost disk space and load time.

## Decision
- Programs are static ELF files. Related commands share one multi-call binary: `/bin/core` (coreutils and the editor), `/bin/demo` (sample programs), `/bin/bench` (measurements); later `/bin/desk`. The name the user typed (`argv[0]`) picks the command.
- Each command is a stub file `/bin/<name>` holding `#!/bin/core` (one line). The program that starts it follows the stub, one level only: a stub pointing at another stub is not a valid program. Since `init` never calls `fs`, the caller's `libos` reads the files (ADR-22).
- `spawn` only, no `fork`.

## Rejected alternatives
Dynamic linking, `fork`.

## Consequences
- A stub costs one 4 KiB block on the disk; `/bin` with 33 core commands, the shell, demo and bench programs is 276 KB (budget 2 MB).
- Every process carries its own copy of its binary's pages (`init` copies the image): a multi-call binary grows every process of it. Measurement programs moved out of `demo` into `bench` for that reason (process cost stays at 240 KiB, budget 256 KiB).
