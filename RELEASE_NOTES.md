# seOS 0.7.0

seOS is a small operating system for ARM64 edge devices. It runs on the seL4® microkernel; everything above the kernel is written in Rust, and apps are WebAssembly modules. This is the first public release.

## Install

You need a Mac with Apple silicon and VirtualBox 7.2 or later.

1. Download `os-0.7.0.ova` below.
2. In VirtualBox: **File → Import Appliance…**, then **Start**.
3. Log in as `alice`, password `alice`, and choose a new password.

Coming from 0.6.0? Install 0.7.0 as a new VM: 0.6.0 cannot update itself. Step by step: `docs/user-guide/install.md`.

## What is new since 0.6.0

- **Updates.** `update apply` installs a signed bundle in the slot that is not running, then restarts into it. If the new version does not start, or crashes in its first minute, seOS goes back to the old one by itself. Older versions and other machines' bundles are refused.
- **Real WebAssembly programs.** CPython, Lua, zstd, brotli, xz, an image library, an ONNX model, RustCrypto, C++ with exceptions and Go (TinyGo) run and give the same output as Wasmtime on a Mac.
- **Both engines checked against WebAssembly's own test suite** (about 65,000 checks each). The fast engine now has garbage collection and exceptions.
- **Apps the interpreter cannot run** (for example, ones using exceptions) switch to the fast engine by themselves, when their signed compiled file is there.
- **A software watchdog** restarts a hung system on every machine, VirtualBox included.
- **Shorter, plainer docs**, and a threat model (`docs/security/threat-model.md`).

## Before you start

- **VMs only.** No image for real boards yet. The OVA needs Apple silicon.
- **One CPU core.**
- **The fast WebAssembly engine needs your own key.** The image trusts no signing key. Until you add one, apps run on the interpreter only (`docs/user-guide/wasm.md`).
- **Not formally verified.** The seL4 proofs do not cover the configuration seOS runs: it uses four small kernel patches (`docs/security/tcb.md`).
- **Alpha.** Do not use it for anything that matters yet. Known limits: `docs/security/known-limits.md`.

## Checking the download

`SHA256SUMS` lists the files' hashes. Update bundles for this and later releases are signed with this public key:

```
0cf1ed0ffb70cc8544978963987b06a506563176320995cd7309fe6686ba2a82
```

## Source code of the GPL parts

The image contains the seL4 kernel and its boot loader, licensed GPL-2.0, with seOS's patches. Their exact source is attached to this release (`seL4-source-0.7.0.tar.gz`). See `LICENSING.md`.

Every change: `CHANGELOG.md`.
