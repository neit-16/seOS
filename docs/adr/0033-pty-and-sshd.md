# ADR-33: pseudo-terminals in `ui`, and `sshd` on `sunset`

**Status:** Accepted.

## Context
The edge plan manages seOS over SSH.
- The maintainer chose the `sunset` crate.
- The maintainer chose RustCrypto for SSH beside `ring` for TLS, one per binary.
- A session needs a terminal that has no window: programs keep their line discipline, Ctrl+C and raw mode, while `sshd` carries the bytes.

## Decision

### Pseudo-terminals live in `ui`
`ui` already owns terminals: the console, Terminal windows, line mode and raw mode, Ctrl+C through `init::INTERRUPT`, and which program is in the foreground.
- **Opening:** `ui::PTY_OPEN` opens one with no window. `offset` is the uid its programs run as; only root may name another user.
- **Writes from programs:** output goes into a buffer for the master instead of a window. The buffer holds at most 256 KiB; beyond that the oldest bytes are dropped and counted.
- **Master side** (the caller that opened it):
  - `PTY_WRITE` types bytes, through the same line discipline as a keyboard;
  - `PTY_READ` reads what programs printed, `WouldBlock` if nothing;
  - `PTY_ARM` makes the master wait in `poll` (`Source::Pty`);
  - `PTY_CLOSE` closes it, and so does the owner ending.
- The terminal size is not kept. Programs ask the terminal itself (cursor position report), and the SSH client's terminal answers.

### `sshd`
- **Process:** one process, one `poll` loop over the listener, every connection and every session's master. It is a daemon under `svcd`, as root.
- **Host key:** ed25519, its 32-byte seed in `/etc/ssh/ssh_host_ed25519_key` (0600). OpenSSH's `.pub` line is beside it.
- **Logins:**
  - by password (Argon2id, the crate `accounts` shared with `login`);
  - by a key in `~/.ssh/authorized_keys` (ed25519 only);
  - 3 failures end the connection, and each attempt goes to the system log;
  - an account flagged to change its password is refused (that is done at the console).
- **Sessions:** every session gets a pseudo-terminal, asked for or not, so `ssh host cmd` behaves like `ssh -t`. On the way out, LF becomes CR LF. The shell runs as the user, or `shell -c command` for `exec`.
- **Ending:** when the shell ends, `sshd` sends its exit status, EOF and CLOSE. It closes TCP once its packets are out, then waits up to 3 s for the client to close.
- **Listener lost:** if the listening socket dies (`net` started again), `sshd` ends and `svcd` starts it again.

### `sunset` is patched (an exception to "dependencies as published")
`sunset` 0.6.0 is used from `vendor/sunset`, through `[patch.crates-io]`, with two changes, both listed in `docs/deps.md`:
1. It answered the client's EOF with its own EOF at once. OpenSSH then dropped every byte of a command's output that came after. The fix is RFC 4254, 5.3: an EOF ends one direction only.
2. A server could not end a session: there was no exit-status and no EOF/CLOSE from its side. `Runner::finish_session` adds that.

The patches are to be offered upstream once the maintainer approves posting them, and dropped when upstream has them.

## SFTP and `ssh-keygen`
- **SFTP:** for the `sftp` subsystem, `sshd` starts `sftp-server` (a command of `/bin/core`) as the user, on two pipes, and moves bytes. `sftp-server` speaks SFTP version 3 (OpenSSH's draft-02): files, directories, stat, permissions, rename. It keeps each file's position, so sequential requests need no seek. Times and owners set by the client are ignored (no API yet).
- **Pipes:** they now hold 64 KiB (were 16), and their buffer grows as data comes.
- **`ssh-keygen`:** shares `/bin/sshd` (a stub `#!/bin/sshd`) for its ed25519. It writes `openssh-key-v1` without a passphrase, which the host's `ssh-keygen -y` reads.
- **A third `sunset` patch:** a channel's window is 256 KiB and its packets 32 KiB (they were 1000 bytes).
- **Argon2:** `accounts` keeps Argon2's 8 MiB between checks. A long-lived `sshd` asking for it anew each time ran out of its 16 MiB after the first password, and refused every later one as wrong.

## Consequences
- **IPv6:** QEMU cannot forward a host IPv6 port. Tests reach `sshd` over IPv4 (2222 → 22); inside the guest, the banner answers on `::1`.
- **Exec without a pty:** there is none. Binary output through `ssh host cmd` gets its LFs turned into CR LF; SFTP uses no pty.
- **Window size:** window-change requests from the client are ignored.
- **Crypto updates:** the system now has two cryptography stacks to follow for security updates (`ring` and RustCrypto).
