# Dependency register

Every third-party dependency is declared **once** in `[workspace.dependencies]` and must be listed here. The budget is at most 32. `cargo xtask budget` fails if one is missing.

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
| `rustls` | TLS 1.3/1.2 client for programs (ADR-29). No default features: `ring` and `tls12`; `no_std`, unbuffered API | in `/bin/fetch` only (with the three below: about 750 KB) | Apache-2.0/ISC/MIT |
| `ring` | rustls's cryptography (ADR-29). Named for its feature `less-safe-getrandom-custom-or-rdrand`, which targets without an OS need; its aarch64 assembly is linked by `crates/tls/build.rs` | about 290 KB of `/bin/fetch` | Apache-2.0 AND ISC |
| `getrandom` | ring's source of random bytes: the `custom` hook, which `crates/tls` points at `devices` (`libos::random`) | very small | MIT/Apache-2.0 |
| `sunset` | SSH server for `sshd`: IO-less, `no_std`; its cryptography is RustCrypto (x25519, ed25519, chacha20-poly1305, AES-GCM, SHA-2), not `ring` | in `/bin/sshd` only | 0BSD |
| `ed25519-dalek` | The SSH host key kept as its 32-byte seed in `/etc/ssh/ssh_host_ed25519_key` (sunset's key type) | in `/bin/sshd` only | BSD-3-Clause |
| `getrandom04` | getrandom 0.4, which sunset's RustCrypto uses: its `custom` backend (`--cfg getrandom_backend="custom"`), pointed at `devices` by `sshd` | very small | MIT/Apache-2.0 |
| `webpki-roots` | Mozilla's list of trusted CAs (CCADB), compiled into programs that use TLS | about 70 KB of `/bin/fetch` | CDLA-Permissive-2.0 |
| `wasmi` | The WebAssembly interpreter of `/bin/wasm` (ADR-36; the plan names it): `no_std` with `alloc`, no default features; `validate`, `libm`, and `simd` and `unstable` (guaranteed tail calls on the nightly toolchain, ADR-40); `memory64` (ADR-65). Pulls in `wasmparser`, `wasmi_core`, `wasmi_ir`, `wasmi_collections`, `spin`, `libm`, `bitflags` (all MIT or Apache-2.0) | in `/bin/wasm` only | MIT/Apache-2.0 |
| `wasmtime` | The second WebAssembly engine (ADR-42; the earlier spike measured it): `/bin/aot` runs modules compiled ahead of time, `no_std`, features `runtime`, `gc` and `gc-drc` (GC, exceptions, typed function references: ADR-65; no new crate), and,, `component-model` (WASI Preview 2 components, ADR-43; it adds `semver`, `indexmap`, `encoding_rs` and the `bindgen!` macro, which reads the WIT of WASI 0.2.12 vendored in `apps/wasm/wit/deps`, Apache-2.0 WITH LLVM-exception); `xtask` compiles and signs them (`cranelift`, `std`, `component-model`, `gc`, `gc-drc`). Pinned with `=`: a compiled module works only with the same version. Pulls in Cranelift on the host only; on seOS `wasmtime-environ`, `pulley-interpreter`, `object`, `gimli`, `postcard`, `hashbrown`, `target-lexicon` and others (37 crates in its tree, 9 used only at build time; MIT, Apache-2.0, BSD-2-Clause, Zlib) | in `/bin/aot` only | Apache-2.0 WITH LLVM-exception |
| `wasm-smith` | `cargo xtask fuzz-engines`: random valid WebAssembly modules, run on both engines and compared; the Bytecode Alliance's generator, the one Wasmtime fuzzes itself with. Host only | none on seOS | Apache-2.0 WITH LLVM-exception |
| `arbitrary` | The random input `wasm-smith` reads (`Unstructured`); host only | none on seOS | MIT/Apache-2.0 |
| `wast` | `cargo xtask spec` (ADR-65): reads WebAssembly's specification tests (`.wast`) and encodes their modules; the Bytecode Alliance's parser. Host only | none on seOS | Apache-2.0 WITH LLVM-exception |
| `wasm-encoder` | `cargo xtask spec`: the component holding a test file's modules for `/bin/aot` (already under `wasm-smith`); host only | none on seOS | Apache-2.0 WITH LLVM-exception |
| `wasmparser` | `cargo xtask spec`: the proposals each test module needs, and its imports (already under `wasmi` and Wasmtime); host only here | none on seOS | Apache-2.0 WITH LLVM-exception |
| `rand_chacha` | ChaCha20 generator behind `devices::RANDOM`, keyed from the entropy pool and re-keyed after every request. No default features | small, `devices` only | MIT/Apache-2.0 |

Both rust-sel4 crates come from `github.com/seL4/rust-sel4`, tag `v6.0.0`, which targets seL4 17.0.0.

Our own crates (declared with `path =`, such as `resource`) do not count toward the budget.

## Patched dependencies

The project uses dependencies as published. An exception is made only for a bug that breaks a feature, with the patch kept small, listed here and offered upstream (posting it needs the maintainer's approval: an outward action). It is dropped once upstream has the fix.

| Crate | Where | Patch | Why |
|---|---|---|---|
| `sunset` 0.6.0 | `vendor/sunset`, through `[patch.crates-io]`. Offered upstream: https://github.com/mkj/sunset/pull/77 (`patches/sunset-upstream/`) has the first and third; the second (the exit status) is upstream's own pull request #75, so it was taken out of #77 | <br>• `Channel::handle_eof` no longer answers the peer's EOF with an EOF of its own. <br>• New `Runner::finish_session(chan, status)`: exit-status, EOF and CLOSE from the server. <br>• earlier, with the `alloc` feature: a channel's window 256 KiB and packets 32 KiB (were 1000 bytes) | <br>• An EOF ends only the sender's direction (RFC 4254, 5.3). Answering it at once made OpenSSH drop a command's output when the client's stdin was empty (`ssh host cmd < /dev/null`, scripts). <br>• sunset 0.6 had no way for a server to end a session, so `ssh host cmd` never got the command's exit code. <br>• 1000-byte windows held `scp` at 15 MB/s, the client waiting for a window adjustment after every packet |
| `wasmi_ir` 2.0.2 (part of `wasmi`) | `vendor/wasmi_ir`, through `[patch.crates-io]`. Prepared for upstream as a private security report and a pull request (`patches/upstream/wasmi-store-lane-offset/`), for the maintainer to send: Wasmi asks for private reports, and that people, not agents, post them | `decode::StoreLaneOp` reads its `offset` as `Offset`, as the encoder writes it (was `u64`). Plus a round-trip test | <br>• Without `memory64`, `Offset` is 4 bytes and the decoder read 8: `v128.store8_lane`/`store16_lane` from a local, with an offset of 65,536 or more or to a memory other than 0, were decoded 4 bytes off. <br>• `wasmi` then reached `unreachable_unchecked`: a panic in debug builds; in release builds a wrong trap, a wrong result or a segmentation fault. <br>• Found by `fuzz-engines`; affects 2.0.0-beta.4 to 2.0.2 |
| `smoltcp` 0.14.0 | `vendor/smoltcp`, through `[patch.crates-io]`. Prepared for upstream as a pull request (`patches/upstream/smoltcp-neighbor-rate-limit/`), for the maintainer to send | `neighbor::Cache`: one ARP/NDP quiet time per address asked for (a map of at most 8), not one for the whole cache. With all 8 still quiet, every address waits, as before. Plus a test line | <br>• After an ARP request for one address, the first packet to any other new neighbor waited up to 1 s. <br>• At boot the gateway's ARP waited behind the DNS server's: the first ping took 0.6–0.9 s, and NTP was late with it. <br>• A device talking to several LAN peers paid up to a second for each new one |
| `wasmi_core` 2.0.2 (part of `wasmi`) | `vendor/wasmi_core`, through `[patch.crates-io]` (ADR-56). seOS-only: not offered upstream (an OS with virtual memory does not need it) | `GROWTH_RESERVATION`: the capacity a new memory buffer takes at once, set by `/bin/wasm` to the memory a module asked for by name. `/bin/wasm` names `wasmi_core` directly to set it | <br>• `wasmi` grows a memory's `Vec` by doubling it; on seOS capacity is real memory, so a module stopped at a power of two, far below what it was promised (32 MiB of 46) |

