# ADR-63: Signed update bundles

**Status:** Accepted.

## Context

- An update replaces the inactive boot slot and system slot (ADR-62) with a release built on the build machine.
- The machine must refuse a bundle that is not that, whether altered in transit or made by someone else, before it writes a byte. Otherwise a bad bundle could fill the slot it would try next.
- The maintainer keeps the release's signing key (the remote-update plan).

## Decision

**The format** (`crates/update`, no I/O, no allocation, host tested):
- one header page;
- the boot image (the elfloader's EFI image), padded to a page;
- the system slot's image as records of its non-zero 4 KiB blocks: the block's number, then its bytes.

**The header** holds:
- the magic `seOSupd1`, the signer's Ed25519 key and the signature;
- the version;
- each part's length and SHA-256;
- the slot's size in blocks.

**The signature covers the magic, the version, the lengths and the hashes.** So the header is checked alone first:
1. a trusted key;
2. its signature;
3. zero padding and sane lengths.

Then each part is hashed as it is read and compared with the header's hash, and every record must lie within the slot.

**`cargo xtask update-bundle [--platform vbox|qemu-efi] [--key <file>]`:**
- builds a release (the release's settings, no test files);
- signs it with the 32-byte secret in `<file>`, or the development key (`target/update-dev.key`, made on first use);
- writes `target/dist/updates/seos-<version>-<platform>.upd`.

A bundle is for one machine: its boot image carries the machine's device tree.

**`update verify <bundle>` on seOS** (`coreutils`):
- checks a bundle as `update apply` will, reading it 64 KiB at a time;
- trusts the public key built into it (`SEOS_UPDATE_KEY`, else the development key's). That program sits on the read-only system slot, which only an update replaces.

**Test disks carry three bundles** (`/usr/local/share/update-tests`): whole, with one byte of the boot image changed, and signed with another key. The suite checks that the first is valid and the others are refused, each for its own reason.

## Rejected alternatives

| Alternative | Why not |
|---|---|
| The `.aot` format (ADR-42) as it is | It signs one module and its source's hash; a bundle has two parts and a version, and should be refused from its header alone |
| Signing the whole file (one hash at the end) | A bundle would be written before it is known to be good, or held whole in a 256 MB machine's memory |
| The trusted key in `init` | `init` never reads a bundle; the program that does is on the same read-only, update-only slot |
| Compressing the system records | A new dependency for 10 MB; zero blocks are already left out |

## Consequences

- **Size:** a release bundle for VirtualBox is 9.9 MB (boot image 1.1 MB, 2,128 of 12,288 system blocks).
- **Release key:** until the maintainer provides one (`SEOS_UPDATE_KEY` at build time), releases trust the development key on the build machine. Known limits.
- **`/usr/lib/os-release`** (moved from `/etc`, which an update keeps) and `uname` give the running slot's version.

## Amended (the open-source review)

- **No downgrade unless asked.** `update apply` refuses a bundle whose version is older than the running one (`update::not_older`: `major.minor.patch`, a pre-release below its release), or that is not such a version. A network or a server in the middle could otherwise serve an older signed release with known holes. `update apply --downgrade` installs it when the operator means it; `update rollback` is unchanged.
- **No release with the development key.** `cargo xtask release` and `update-bundle` stop unless `SEOS_UPDATE_KEY` names the release key (64 hexadecimal digits). Test builds keep the development key.
- **A bundle names the kind of machine it is for** (`vbox`, `qemu-efi`, `qemu`), signed with the rest (bytes 224..240; magic `seOSupd2`). `update apply` compares it with `VARIANT_ID` in the running slot's `/usr/lib/os-release` and refuses another machine's bundle, `--downgrade` or not: its boot image carries that machine's device tree, and would fail its two tries.
