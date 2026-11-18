# ADR-29: TLS in the application's process, and the clock from SNTP

**Status:** Accepted.

## Context
This adds HTTPS (`fetch https://`). That needs three things:
- TLS;
- a list of trusted certificate authorities (CAs);
- a correct wall clock, because certificates have validity dates.

Until now the clock came only from the PL031 RTC. `devices` read it once at boot and counted forward from there.

## Decision

### Where TLS runs
TLS runs **in the application's process**, as a library: the `crates/tls` crate gives `TlsStream::connect(host, port, extra_roots, timeout)`, with `read`, `write` and `write_all`, over `libos::net::TcpStream`. `net` still carries only TCP. Reasons:
- **Fault domain:** a bug in the TLS parser hurts only that program, not every connection in the system.
- **No new IPC:** `net`'s protocol does not change, and data still crosses one server (app → `net`).
- **Keys stay with the program:** session keys and decrypted data never leave the program that owns them.

### The TLS library
- **rustls 0.23** with **ring 0.17**, TLS 1.3 and TLS 1.2 (AEAD cipher suites only). rustls's `no_std` build offers only the unbuffered API; `crates/tls` turns it into a blocking stream (about 300 lines).
- **CAs:** Mozilla's list (`webpki-roots`), compiled in. `fetch --cacert <file.pem>` adds more CAs.
- **No way to skip certificate checks.**
- **Clock:** certificates are checked against `libos::wall_clock()`. If that clock is (the release date), the error says the clock is wrong rather than that the certificate is invalid.
- **Randomness:** from `devices` (`libos::random`), through getrandom's `custom` hook. Ring requires its feature `less-safe-getrandom-custom-or-rdrand` on targets without an OS.

### Ring's assembly
On aarch64, ring's Rust code calls assembly routines, but ring's build script builds them only for named operating systems, and our target has `target_os = "none"`.
- `crates/tls/build.rs` assembles the ELF (`-linux64`) files that ring ships pregenerated, using Xcode's `clang`, archives them with the toolchain's `llvm-ar`, and links them.
- Ring's C code is built with `-ffreestanding -DRING_CORE_NOSTDLIBINC=1` (`.cargo/config.toml`).
- rust-sel4 reaches the same result with a fork of ring 0.17.8 that treats `none` like Linux. We keep the released ring 0.17.14 and its security fixes.
- No new host tool.

### Program size
TLS adds about 750 KB:
- ring about 290 KB, of which P-256's precomputed table is 151 KB;
- rustls about 200 KB;
- the CA list and certificate checks about 100 KB.

It cannot fit the 512 KB budget for a program. The decision:
- `fetch` becomes its own program, `/bin/fetch` (774 KB), with a budget of **1 MB**, the same as a server (`fetch_bytes` in `cargo xtask budget`).
- `core` stays small (116 KB).

### The clock: SNTP
- **The query:** once the network is up, `net` asks for the time once by SNTP (RFC 4330, UDP 123).
  - The servers are `time.cloudflare.com pool.ntp.org time.google.com` by default, one per attempt in turn. `pool.ntp.org` alone was not enough: from the reference network it resolved to a server that never answered. `/etc/network` can set `ntp = <host> [<host>...]`, or `ntp = off`.
  - The request carries a random transmit time, which the answer must echo.
  - The answer is used only if it is from the server's address and port, and the server says it is synchronised (stratum 1–15).
  - If no answer comes, `net` retries after 5, 10, 20 and 40 s, then keeps the RTC's time and logs one line.
- **Setting the clock:** `devices` has a new request, `SET_WALL_CLOCK` (µs since the epoch, plus where the time came from), allowed for system processes and root only.
  - It also has `CLOCK_SOURCE`, which reports where the time came from.
  - `date` prints that source, and root can set the time with `date -s <seconds>`.
  - `devices` now keeps the clock in µs.
  - `fs` reads the time again every minute, so file times follow a change.
- **No periodic sync:** the clock is synced once per boot, so nothing wakes up while the system is idle.

## Rejected alternatives
- **TLS in `net`, offered to programs as socket handles:** it fits a server's 1 MB without an exception, and the system would hold only one copy of TLS. But it adds about 400 lines to `net`'s event loop and about 0.5 MB of buffers for 8 sessions, and a TLS bug would restart `net` and drop every connection. The maintainer chose the program-side option.
- **Pure-Rust crypto (RustCrypto) in place of ring:** it needs about 8 more direct dependencies, which goes over the budget of 20, and its rustls provider is still alpha.
- **Vendoring ring with the one-line patch:** 8 MB of sources in the repository.
- **Passing the patch with `cargo --config patch…`:** it rewrites `Cargo.lock` every time the build switches between the host and the target.
- **NTS (authenticated time):** out of scope; it is in the backlog.

## Consequences
- **SNTP is not authenticated:** someone on the network path can set a wrong time, and so make an expired certificate look valid or a valid one look expired. The random transmit time stops off-path forgery only. Most systems' SNTP has the same weakness; NTS would remove it.
- **No revocation checks** (OCSP or CRL). The CA list is updated with each release.
- **Dependencies:** 4 new ones (`rustls`, `ring`, `getrandom`, `webpki-roots`), so 16 in all (budget 20). Transitive ones come with them: `rustls-webpki`, `rustls-pki-types`, `untrusted`, `subtle`, `zeroize`, `cfg-if`.
- **Each program that uses TLS pays about 750 KB** on disk and in RAM while it runs.

## Effect on simplicity, resources and speed
- No new process, thread or IPC message type. `devices` has two new codes.
- `net` gains about 120 lines (SNTP), `fetch` 774 KB, `core` 6 KB less.
- The RAM in use at the login screen does not change.
