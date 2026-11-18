# Known security limits

Written for the release notes; each item says when it is addressed.

| Limit | Why | Until |
|---|---|---|
| **DMA without an IOMMU.** A driver that programs a device for DMA (`fs` with the NVMe disk, `net` with the network card) can make the device read or write any physical memory, the kernel's included. | VirtualBox ARM offers no IOMMU (`IommuType_None`), and QEMU's would not match it. seL4's capability isolation does not cover device DMA. | No fix planned for the first release: drivers (`fs`, later `net`, `ui`'s USB) are trusted system processes. |
| **Demo accounts with known passwords.** The image has `root`, `alice`, `bob` with passwords equal to their names. | Demo and tests. | Each must choose a new password at its first login (flag `change`); `docs/user-guide/accounts.md` says so. |
| **Randomness from software only.** No hardware generator on either target; entropy comes from counter jitter at boot, the RTC and the seed kept on the disk. Measured min-entropy of the jitter: 0.31-0.92 bits per sample on VirtualBox, 0.31-0.47 on QEMU (4096 samples per boot, about 1,270 bits at worst before the disk seed). The first seed is written by `xtask` when the image is built, so copies of one image (one OVA) share it until their first boot replaces it. | VirtualBox ARM has no RNG device, the M1 no `RNDR`. | Mix in key and network interrupt timings (planned; not done). |
| **The execute bit is checked by the caller** (`libos`), not by a server. | Whoever can read a program can copy its code and run it anyway; `fs` enforces the read right. | By design (ADR-23). |
| **`login` is trusted by its image digest.** Anyone who can replace `/bin/login` with another image only breaks the login screen (`init` refuses it), but a bug in `login` gives root. | No identity server (ADR-23). | — |
| **Restarting `fs` loses writes younger than a second** after a crash (`svc restart` syncs first). | Block cache in `fs`, no journal. | After the first release (journal). |
| **The service log is plain text readable by `admin`.** It holds user names of failed logins (as typed). | Mode 640 root:admin. | — |
| **No journal on the disk.** A power cut loses up to a second of changes and, if it hits a write-back, can damage the file system. | ext2 without journal (ADR-21). | After the first release. |
| **Test hooks in test builds only.** `fs --selftest` accepts `CRASH` (it panics on purpose, to test its restart). | Testing the restart path. | Normal builds (`run`, `image`) start `fs` without `--selftest`. |
| **No HTTPS, no firewall.** `fetch` speaks plain HTTP; every port a program opens is reachable through the NAT's forwarding rules. | Out of the earlier scope (TLS is work of its own, maintainer decision). | The TLS work, later. |
| **The network link state is read once**, when `net` starts. | `virtio-drivers` keeps the card's configuration; link changes are not reported. | When a target changes links at run time. |
| **USB input: root ports only, US layout.** No hubs, no USB storage or audio; the keyboard's LEDs are not driven (Caps Lock works, its light does not). | the earlier scope (the plan). | After the first release. |
