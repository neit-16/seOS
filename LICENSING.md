# Licensing

seOS is open source. Its own code is licensed under either the **MIT license** ([LICENSE-MIT](LICENSE-MIT)) or the **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE)), at your option. Apache-2.0 adds an explicit patent grant. [NOTICE](NOTICE) names the project's author. There is no commercial license and no paid edition.

Releases up to and including 0.7.0 were published under the MIT license only.

## What the licenses cover

| Part | License |
|---|---|
| seOS's own code: everything in this repository except the parts below | MIT OR Apache-2.0 |
| The seL4 kernel (`kernel/seL4`, fetched by `cargo xtask setup`) | Its own: GPL-2.0-only. seOS runs on it as separate user-level programs |
| seOS's patches to the kernel and elfloader (`kernel/patches`, `kernel/patches-tools`) | GPL-2.0-only, as the code they change |
| seOS's patches to `sunset` (`patches/sunset-upstream`) | 0BSD, as `sunset` |
| The seL4 elfloader (`kernel/seL4_tools`) | Its own: mostly GPL-2.0-only, some files BSD |
| seL4's support libraries (`kernel/util_libs`) | Their own: mostly BSD-2-Clause, some files GPL-2.0 |
| `vendor/sunset` (SSH) | 0BSD |
| Rust dependencies (crates.io, rust-sel4) | Their own permissive licenses (MIT, Apache-2.0, BSD, ISC, MPL-2.0...); `cargo xtask licenses` checks that none is copyleft beyond MPL-2.0's file level |
| The font in `crates/font` | OFL-1.1 |

seOS's own code is written in Rust. The parts that run and are not Rust are the seL4 kernel (C, assembly), the elfloader at boot (C), and the cryptography of the `ring` crate (C, assembly).

## The GPL parts of the boot image

The boot image also carries the seL4 kernel and the elfloader under GPL-2.0. Whoever ships a seOS image (an OVA, a disk image) must also offer those parts' source and seOS's patches to them, as the GPL requires.

**Where that source is.** A seOS release (an OVA) carries the seL4 kernel and the elfloader, built from the pinned commits that `cargo xtask setup` fetches (`xtask/src/main.rs`, `SEL4`, `SEL4_TOOLS` and `UTIL_LIBS`: `seL4/seL4` 17.0.0, `seL4/seL4_tools`, `seL4/util_libs`), with seOS's patches in `kernel/patches` and `kernel/patches-tools` of this repository, at the release's tag. A release published from this repository states this in its description. Anyone who passes an image on must keep the same offer.

## Trademarks

seL4 is a trademark of LF Projects, LLC. seOS is not affiliated with or endorsed by the seL4 Foundation. The seL4 kernel in a seOS image carries seOS's patches (`kernel/patches`), so it is a modified seL4, not seL4 itself.

## Contributions

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in seOS by you, as defined in the Apache-2.0 license, shall be dual licensed as above (MIT OR Apache-2.0), without any additional terms or conditions. Each commit carries a `Signed-off-by` line under the [Developer Certificate of Origin](https://developercertificate.org/). See [CONTRIBUTING.md](CONTRIBUTING.md).
