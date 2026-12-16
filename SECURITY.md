# Security policy

seOS is an operating system whose purpose is to keep programs apart, so a way around its boundaries is a security bug. Reports are welcome.

## Reporting a vulnerability

**Do not open a public issue.** Report it privately through GitHub: the repository's **Security** tab, then **Report a vulnerability** (a private advisory). If you cannot use GitHub, email the maintainer at [maivvtien@gmail.com](mailto:maivvtien@gmail.com). Give:

- what you found and where (file, server or program, version or commit);
- how to reproduce it (a `cargo xtask` command, a program, a script);
- what an attacker gains: code running in another process, a read or write of another program's memory or files, a way around a WebAssembly module's rights, a way to run unsigned code, DMA outside a driver's own memory.

You will get an answer within 7 days. A fix is prepared in private and released with an advisory that names you, unless you ask us not to. Please allow 90 days before you publish.

## What is in scope

The boundaries seOS claims: [`docs/security/`](docs/security/) (who it defends against in `threat-model.md`, the trusted computing base in `tcb.md`, the limits we already know in `known-limits.md`), and the decisions behind them in [`docs/adr/`](docs/adr/). A limit listed in `known-limits.md` is a known limit, not a new finding; a way to make it worse is.

## Not in scope

- The seL4 kernel itself, its elfloader and support libraries: report to [seL4](https://github.com/seL4/seL4) (and tell us if seOS's patches to them are involved: `kernel/patches`).
- Third-party crates: report to their authors; tell us so that we can update.
- The demo accounts' passwords (`root`, `alice`, `bob`): every account must choose a new password at its first login (`docs/user-guide/accounts.md`).
- The desktop (frozen) and attacks that need physical access to the machine or a VM's host.

## Supported versions

The latest release and `main`. seOS is alpha software (see the README).
