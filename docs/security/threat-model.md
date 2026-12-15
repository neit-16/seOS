# Threat model

Who seOS defends against, from where, and what each attacker should not get. For v0.7.0.

Related pages:
- [`tcb.md`](tcb.md): which parts are trusted, and what is proven;
- [`capability-model.md`](capability-model.md): who holds which capability;
- [`known-limits.md`](known-limits.md): the limits already known.

A way around a "should not get" below is a security bug: report it as [SECURITY.md](../../SECURITY.md) says.

## What is protected

- **Users' files**, and the account hashes (Argon2id).
- **The system:**
  - the read-only system slot (ADR-62);
  - the keys it trusts: update key, `/etc/aot-keys`, SSH host keys.
- **Isolation between programs**: each program, WebAssembly module, server and driver is its own seL4 process.
- **Availability**: the services keep running and the machine stays reachable over SSH.

## The attackers

### 1. An untrusted WebAssembly module

A module a user runs, possibly from the Internet. This is seOS's main case.

**It reaches:** the WASI calls, and only what `run` options or its manifest grant (ADR-37, ADR-38):
- directories;
- network rules;
- memory;
- CPU.

**It should not get:**
- memory outside its own;
- files outside the directories it was given;
- connections its rules do not allow;
- more CPU than its budget;
- native code it was not compiled to.

**What stands in the way:**
- the engine's sandbox (`wasmi`, or Wasmtime on `/bin/aot`);
- below it, its own seL4 process, which holds only the capabilities for what it was granted;
- the `sandbox` crate's checks of paths and network rules;
- MCS scheduling contexts for CPU (ADR-47);
- fair shares of memory (ADR-39).

**Known weak points:** see `known-limits.md`.
- An engine bug would reach only the module's own process.
- Wasmtime runs without guard pages.
- A module `wasmi` cannot take is handed to `/bin/aot`.
- Several modules together can fill the programs' share of memory.

### 2. A remote attacker on the network

**It reaches** only the open ports: SSH 22, HTTP 80 and HTTPS 8443, mDNS, ping (`/etc/firewall` drops other new connections). In the OVA, the Mac forwards ports on `127.0.0.1` only.

**It should not get:**
- a shell or files without a valid password or key;
- code running in `net`, `sshd` or `httpd`;
- a way past the firewall.

**What stands in the way:**
- parsing is done in separate processes:
  - `net`: smoltcp, and TLS by rustls;
  - `sshd`: sunset;
  - `httpd`;
- a crash ends that process, and `svcmgr` restarts it;
- `sshd` drops a connection after 3 failed passwords, and each try costs an Argon2id hash.

**Known weak points:**
- no per-address lockout;
- the services the image opens by default.

### 3. A local user without root

**It reaches:**
- a shell, and the programs and modules it may run;
- its own files;
- `sudo`, if in `admin`.

**It should not get:**
- other users' files;
- root;
- native code that is neither a program image nor signed by a trusted key (W^X, ADR-42);
- devices or DMA;
- the system slot.

**What stands in the way:**
- `fs` enforces owners and modes;
- `init` maps code executable only from program images or signed `.aot` files;
- drivers and devices are reachable only through their servers.

**Known weak points:**
- the execute bit is checked by the caller, not by `fs` (ADR-23);
- several programs can fill the shared tables and memory (ADR-39).

### 4. A faulty or hostile driver or device

Emulated devices here; real ones later.

**It should not get:** DMA into memory other than its driver's own zones.

**What stands in the way:**
- drivers map their devices' registers read-only, and `dmaguard` checks and writes every DMA address for them (ADR-51);
- on QEMU with `--iommu`, the SMMU also confines each PCI device (ADR-59).

**Known weak point:** VirtualBox has no IOMMU, so a device that starts DMA by itself is not stopped there.

### 5. Whoever supplies an update bundle or a compiled module

**It should not get:**
- its system slot installed without the release key's signature;
- an older release installed in place of a newer one;
- another machine's bundle installed;
- an `.aot` file mapped executable without a trusted key's signature.

**What stands in the way:**
- Ed25519 signatures over the bundle's header and contents (ADR-63);
- the version check (refused unless `--downgrade`);
- the machine named in the signed header;
- `init`'s check of `.aot` files against `/etc/aot-keys` (ADR-42).

**Known weak point:** whoever holds a trusted key can run native code. The keys' secrets stay on the build machine.

## Who is trusted

| Part | If it is compromised |
|---|---|
| seL4 kernel | Everything. Not proven in the configurations seOS runs (`tcb.md`). |
| `init`, `sysinit`, `dmaguard` | Everything. |
| `fs` | Every file. |
| `net` | All network traffic, and the firewall. |
| `devices`, `ui`, `blk`, `nic`, `usb` | Their devices and their clients' data. DMA stays within their zones. |
| `sshd`, `login`, `sudo` | Logins, so root. |
| Root | Everything, by design. |
| Programs and WebAssembly modules | Only what they were given. |
| The build machine | Everything it signs: releases, update bundles, `.aot` files. |

## Out of scope

- **Physical access, and the VM's host.** The host sees and changes all of the VM's memory and disk.
- **Side channels** (caches, timing, speculative execution). MCS bounds CPU time, not what the caches reveal.
- **Bugs in seL4 itself**: report them to seL4. seOS's kernel patches are in scope (`kernel/patches`).
- **The demo accounts' known passwords**: every account must change its password at the first login.
- **The desktop**, which gets no new features.
