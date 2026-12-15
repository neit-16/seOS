# Threat model

Who seOS defends against, and what they should not be able to do. If you find a way around one of these, it is a security bug: see [SECURITY.md](../../SECURITY.md).

Related pages:
- [What seOS trusts](tcb.md);
- [Known limits](known-limits.md);
- [Who holds which capability](capability-model.md).

## 1. A hostile WebAssembly app

This is the main case: you run an app you do not fully trust.

**It must not:**
- read or write memory outside its own;
- reach files outside the folders you gave it;
- open network connections you did not allow;
- use more CPU or memory than its share.

**What stops it:**
- the WebAssembly engine;
- under it, its own seL4 process, which holds only what you granted;
- the CPU budgets of seL4 MCS.

**Weak points:**
- A bug in an engine would reach only the app's own process.
- The fast engine runs without guard pages.
- Several apps together can fill the memory share of all apps.

## 2. An attacker on the network

**It can reach** only the open ports: SSH, HTTP and HTTPS, mDNS and ping. The firewall drops the rest. In the VirtualBox image, only the Mac itself can reach these ports.

**It must not:** log in without a password or key, run code in seOS, or get past the firewall.

**What stops it:**
- Network code runs in separate processes: `net`, `sshd`, `httpd`. A crash ends only that process, and it is restarted.
- TLS is rustls.
- SSH drops a connection after 3 wrong passwords.

**Weak point:** an attacker can reconnect and keep guessing. There is no lockout.

## 3. A logged-in user who is not root

**They must not:** read other users' files, become root, run native code that is not signed, or touch devices.

**What stops them:**
- `fs` checks file owners and modes.
- `init` lets only programs and signed modules run as code.
- Devices are reachable only through their servers.

**Weak point:** several programs together can use up the shared memory and tables, so new programs fail to start.

## 4. A buggy or hostile device driver

**It must not:** make its device read or write memory outside the driver's own.

**What stops it:** drivers cannot program DMA themselves. `dmaguard` checks each address first. On QEMU with an IOMMU, the hardware enforces it too.

**Weak point:** VirtualBox has no IOMMU. A device that starts DMA on its own is not stopped there.

## 5. Someone who hands you an update or a compiled module

**They must not:**
- install a system that the release key did not sign;
- install an older version, or one built for another machine;
- run a compiled module that a trusted key did not sign.

**What stops them:** Ed25519 signatures, a version check and a machine check in `update`, and the key list in `/etc/aot-keys`.

**Weak point:** anyone who holds a trusted key can run native code. Keep the keys' secrets safe.

## What must be trusted

| If this is broken | The attacker gets |
|---|---|
| The seL4 kernel, `init`, `sysinit` or `dmaguard` | Everything |
| `fs` | Every file |
| `net` | All network traffic |
| `sshd`, `login` or `sudo` | Root |
| A driver | Its device and its clients' data |
| An app | Only what it was given |
| The machine that signs releases | Everything it signs |

The seL4 proofs do not cover seOS's setup ([why](tcb.md)).

## Not covered

- Someone with access to the VM's host or the machine itself.
- Side channels, such as timing or caches.
- Bugs in seL4 itself: report them to seL4.
- The demo passwords: everyone must change them at first login.
