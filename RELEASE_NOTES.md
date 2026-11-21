# seOS 0.2.0 — release notes

seOS is a small general-purpose operating system on the seL4 microkernel, written in Rust. Version 0.2.0 adds what a machine on the network needs: HTTPS, IPv6, a firewall, services that restart themselves, SSH with `scp` and `sftp`, and a headless build for edge devices. The desktop of 0.1.0 is still there.

## Install (VirtualBox)

1. Download `os-0.2.0.ova`.
2. In VirtualBox: **File → Import Appliance**, choose the file, keep every default, **Finish**.
3. Select **seOS**, click **Start**. The login screen comes in about 1.6 s.

Details and troubleshooting: `docs/user-guide/install.md`.

## Requirements

- A Mac with Apple Silicon (M1 or later), macOS 13 or later.
- Oracle VirtualBox 7.2 or later.
- The VM has 1 GB of RAM because VirtualBox requires it for ARM; seOS itself uses about 19 MB at the login screen and 26 MB with three applications open.

## Accounts

| User | Password | Notes |
|---|---|---|
| `alice` | `alice` | Administrator (may use `sudo`) |
| `bob` | `bob` | Ordinary user |
| `root` | `root` | |

Every account must choose a new password at its first login, on the VM's screen. SSH refuses an account until it has.

## New since 0.1.0

- **SSH** (port 22; the Mac's port 2222 reaches it): log in by password or key, run commands, copy files with `scp` and `sftp`, make keys with `ssh-keygen`. From the Mac: `ssh -p 2222 alice@127.0.0.1`.
- **HTTPS**: `fetch https://…` checks certificates; `httpd --tls` serves HTTPS (the Mac's port 8443).
- **IPv6** next to IPv4; DNS, mDNS (`name.local`), DHCP options, network settings (`ip`, `hostname`, `/etc/network`).
- **A firewall** (`fw`, `/etc/firewall`): inbound connections are refused unless allowed; outbound rules per user.
- **Services** (`svc`, `/etc/services`): `httpd` and `sshd` start at boot and start again if they crash.
- **Diagnostics**: `dig`, `traceroute`, `capture` (pcap files), `netperf`, `ss`, `nc`.
- **A headless build** for edge devices: no screen or desktop, a serial console and SSH, in about 7 MB of RAM. It is built from source (`cargo xtask run --headless`; `docs/user-guide/headless.md`); this OVA is the desktop build.
- Less memory: password checks give their 8 MB back at once.

## Measured (Apple M1, VirtualBox 7.2.22)

| | Budget | Measured |
|---|---|---|
| OVA file | ≤ 20 MB | 2.9 MB |
| Start to the login screen | ≤ 5 s | 1.6 s |
| RAM at the login screen | ≤ 24 MB | 19 MB |
| RAM with Terminal, Text Editor and File Manager open | ≤ 64 MB | 26 MB |
| RAM, headless build, idle with `sshd` (QEMU) | ≤ 12 MB | 6.7 MB |
| Mac CPU while idle: seOS's share | ≤ 2 % of a core | 0.2 % |
| Mac CPU while idle: the whole VM | | 4.2 % (most of it VirtualBox redrawing its screen; see Known limitations) |
| Key to screen / opening an application | ≤ 16 ms / ≤ 200 ms | 0.7 ms / 11 ms |
| TCP download through NAT / HTTPS | ≥ 20 MB/s | 88 MB/s / 54 MB/s |
| `scp` up / down (48 MiB) | ≥ 20 MB/s | 24 MB/s / 24 MB/s |
| Our own code / dependencies | no limit / ≤ 32 | 31,047 lines of Rust / 19 |

## Known limitations

- The screen size is fixed (1920 × 1080 by default, `/etc/ui`); it does not follow the VirtualBox window (no Guest Additions). Use View → Scaled Mode.
- No Guest Additions, no IOMMU, one CPU.
- Apple Silicon Macs only.
- VirtualBox for ARM is still new.
- Each program has one window; a restart of the `ui` service closes all windows.
- SSH gives every session a terminal, so `ssh host cmd` changes line ends in binary output (use `scp`). Window size changes from the client are not passed on.
- Idle, the VM costs the Mac about 4 % of a core. seOS's own part is 0.2 %; the rest is VirtualBox, which redraws the whole 1920 × 1080 screen 50 times a second for its `QemuRamFB` display (ADR-28).
- A lot of output on the serial console slows the network and disk services meanwhile (the console waits on the serial port).
- Keep the VM's serial port off, or set it to **Raw File** to collect a log. The *Disconnected* mode hangs VirtualBox's firmware before seOS starts.
- Tested on an Apple M1 with VirtualBox 7.2.22 only.
- Timers (sleep, key repeat) have 10 ms steps.
