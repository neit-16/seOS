# Dependency register

Every third-party dependency is declared **once** in `[workspace.dependencies]` and must be listed here. The budget is at most 20. `cargo xtask budget` fails if one is missing.

| Crate | Why | Size impact | License |
|---|---|---|---|
| `sel4` | Official Rust bindings for the seL4 API (ADR-1) | part of `init` (see `budget.json`) | BSD-2-Clause |
| `sel4-root-task` | Root task entry point, stack and panic handling (ADR-1) | part of `init` | BSD-2-Clause |
| `dlmalloc` | Allocator for `init`'s heap; already pulled in by `sel4-root-task` | part of `init` | MIT/Apache-2.0 |
| `log` | Standard logging facade with levels and module names | very small | MIT/Apache-2.0 |
| `sel4-sys` | Raw seL4 system calls for programs started by `init` (`crates/rt`): register-only IPC, so programs need no TLS or the full `sel4` crate state; already built as part of `sel4` | very small | BSD-2-Clause |
| `fdt` | Read device addresses and IRQs from the boot DTB instead of hard-coding them; no dependencies, also used by rust-sel4's own loader tests | small | MPL-2.0 |
| `argon2` | Password hashing for `login`, `sudo`, `passwd`: Argon2id, m = 8 MiB, t = 3; RustCrypto, `no_std` with `alloc`, no default features. Also used by `xtask` to hash the demo accounts | in `login` only (see `budget.json`) | MIT/Apache-2.0 |
| `sha2` | SHA-256: `init` checks the privileged `login` image against the digest built into it (ADR-23); `devices` mixes entropy into its pool. RustCrypto, no default features | small | MIT/Apache-2.0 |
| `virtio-drivers` | The virtio-net driver's virtqueues, feature negotiation and PCI transport (the plan names it). No default features, `alloc` only. `drivers/virtio-net` provides its DMA, bounce buffers and PCI configuration access | in `/sbin/net` only | MIT |
| `smoltcp` | TCP/IP for `net`: IPv4, ARP, ICMP, UDP, TCP, DHCP, DNS; `no_std`, chosen by the plan | in `/sbin/net` only (net is 120 KB) | 0BSD |
| `zerocopy` | Already a dependency of `virtio-drivers`; named directly only because its `Transport` trait bounds use it (our 32-bit queue register wrapper, ADR-24) | none (already built) | BSD-2-Clause/Apache-2.0/MIT |
| `rand_chacha` | ChaCha20 generator behind `devices::RANDOM`, keyed from the entropy pool and re-keyed after every request. No default features | small, `devices` only | MIT/Apache-2.0 |

Both rust-sel4 crates come from `github.com/seL4/rust-sel4`, tag `v6.0.0`, which targets seL4 17.0.0.

Our own crates (declared with `path =`, such as `resource`) do not count toward the budget.
