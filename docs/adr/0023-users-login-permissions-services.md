# ADR-23: Users, login, file permissions, randomness, service manager

**Status:** Accepted.

## Context
This adds users. Three rules constrain the design: identity must come from something the kernel sets (the badge, ADR-6), never from a message; there is no `auth` server (the plan); and `init` never calls a server (ADR-22). The same change makes the system services restart on their own, which until now only `fs` did, with a fixed limit.

## Decision
- **Identity lives in `init` and in badges.** Each process has a uid, a gid and a real uid, inherited by its children. `init` puts the uid in bits 32-47 of every server handle's badge (`ipc::badge_with_uid`; bits 0-15 handle, 16-31 client index). `fs` and `devices` take the caller's uid from the badge. Only uid 0 may start a child with another identity (`SpawnHeader::uid`, `gid`).
- **The way to root is a privileged image, not a cap.** `xtask` builds `login` first and passes its SHA-256 and length to `init`'s build (`LOGIN_SHA256`, `LOGIN_LEN`). When a process starts an image with that digest, `init` runs it as uid 0 with the caller's uid as real uid, like a setuid binary. `login` is a multi-call binary: `login`, `sudo`, `passwd`, `useradd`, `userdel` (stubs `#!/bin/login`). Each checks the real uid and the account files itself; `sudo` requires the `admin` group and the user's password. The console's leader is `/bin/login`, sent by `fs` after mounting (`LEADER_IMAGE`); `init` refuses an image with another digest.
- **Accounts are text files.** `/etc/users` (mode 600): `name:uid:gid:home:argon2id$m=8192,t=3$<salt>$<hash>:flags`; the flag `change` forces a new password at the next login. `/etc/names` (`name:uid:gid:home`, readable by all) and `/etc/groups` (`name:gid:members`) let `fs` and the commands map ids to names. Updates go to a temporary file, then a rename. Argon2id with 8 MiB and 3 passes takes 15-55 ms on the M1 (budget 1 s); the memory is `login`'s and freed when it exits. 5 wrong passwords in a row lock the prompt for 30 s; an unknown name costs the same hash and gets the same message.
- **Permissions are checked in `fs`.** The caller's groups come from `/etc/groups` (reloaded when `/etc` changes). Search (`x`) on every directory walked; `r`/`w` on open; `w` and `x` on the parent to create or remove; the sticky bit on `/tmp` (1777); `chmod` by the owner or root, `chown` by root. ext2 stores owner, group and mode in the inode (`i_uid`, `i_gid`, `i_mode`); files in `/tmp` keep them in RAM. New files get the caller's uid and gid, mode 644 (directories 755). Running a program needs an execute bit, checked by `libos` in the caller: whoever can read a program can run its code anyway.
- **Randomness in `devices`.** Neither target has a usable hardware source (no RNG device in VirtualBox ARM; no `RNDR` on the M1; `ID_AA64ISAR0_EL1` traps at EL0). Entropy is mixed with SHA-256 into a pool: 4096 samples of counter jitter at start, the RTC, and `/var/lib/random-seed` (mode 600), which `fs` gives `devices` at every boot (`ADD_ENTROPY`) before storing a fresh one. `RANDOM` returns ChaCha20 output and re-keys the generator from its own output.
- **The service manager is part of `init`** (ADR-3). The built-in `services.conf` lists `ui`, `devices`, `fs`, `login` with `binary`, `after`, `restart`, `memory`, `caps`; `init` checks `after` and `caps` against its code at start. `/etc/services`, sent by `fs` after mounting, may change `restart` and `memory`. A crashed service starts again at once, then after 100, 400, 1600 ms; the 5th crash within 60 s stops it, with a log line. The backoff timer is `devices`: `init` writes the deadline in `DevPage` and signals it; `devices` signals `init`'s own notification. `svc list`, `svc restart <name>` (root).
- **Calls owed by a dead server end with `Closed`.** `crates/server` publishes the request being handled and the deferred ones in `abi::Waiting` (in the page each server shares with `init`); when a server ends, `init` rewrites those callers' registers. *ADR-47: MCS reply objects replace this; `abi::Waiting` and the `pc` rewrite are gone.*
- **The system log is a 64 KiB ring in `init`**: `init` appends its log records, `fs` drains them in batches into `/var/log/system.log` (root:admin, 640) when signalled (`NOTIFY_LOG`). At 1 MiB the file becomes `system.log.1`, replacing the previous one. `login` and `sudo` append their events (logins, failures, refusals) to the same file. `logs` prints both files.

## Rejected alternatives
- **An identity cap given to `login`**: seL4 caps cannot carry "may choose a uid" without a server checking it, and `init` would have to trust whoever holds the cap; the image digest ties the privilege to code built with the system.
- **An `auth` server**: one more process; the plan excludes it.
- **Permission checks in `libos`**: a program can send IPC directly; only the server's check counts (`sectest` sends such requests).
- **A dedicated log server**: one more process and IPC on every log line; `init` writes to memory and never waits.
- **A service manager process**: it would need `init`'s IRQControl, process table and restart rights anyway (ADR-3).

## Consequences
- Rebuilding `login` changes `init` (the digest), so both are built together by `xtask`.
- `fs` must be trusted to enforce permissions and the drivers with DMA are trusted (no IOMMU, `docs/security/known-limits.md`).
- Restarting `fs` drops its cache: `svc restart` syncs first; a crash loses writes younger than a second.
- `init` grows by the service manager and SHA-256 (318 → 377 KB, budget 512 KB).

## Effect on simplicity, resources and speed
No new process, no kernel change. Three new dependencies (`argon2`, `sha2`, `rand_chacha`, all RustCrypto). Login hash 19 ms median; `spawn` + `exit` unchanged (224 µs).
