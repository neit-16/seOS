# seOS 0.1.0 — release notes

seOS is a small general-purpose operating system on the seL4 microkernel, written in Rust. Version 0.1.0 is the first release: log in, use a desktop with a Terminal, a Text Editor, a File Manager and System Info, use the network, and keep your files.

## Install (VirtualBox)

1. Download `os-0.1.0.ova`.
2. In VirtualBox: **File → Import Appliance**, choose the file, keep every default, **Finish**.
3. Select **seOS**, click **Start**. The login screen comes in a few seconds.

Details and troubleshooting: `docs/user-guide/install.md`.

## Requirements

- A Mac with Apple Silicon (M1 or later), macOS 13 or later.
- Oracle VirtualBox 7.2 or later.
- The VM has 1 GB of RAM because VirtualBox requires it for ARM; seOS itself uses about 19 MB when idle, 32 MB with three applications open.

## Accounts

| User | Password | Notes |
|---|---|---|
| `alice` | `alice` | Administrator (may use `sudo`) |
| `bob` | `bob` | Ordinary user |
| `root` | `root` | |

Every account must choose a new password at its first login.

## Features

- A graphical login screen and desktop (beeswax theme), with windows that move, resize, minimise and close, a taskbar, and an application menu (`/etc/apps`).
- Terminal (the seOS shell: pipes, redirection, history, completion; about 40 commands), Text Editor, File Manager, System Info, Paint.
- Files on an ext2 disk, kept across restarts; users, groups and permissions.
- Networking through VirtualBox's NAT: DHCP, DNS, `ping`, `fetch http://…`, `httpd` (reachable from the Mac at http://localhost:8080).
- USB keyboard and tablet (no mouse capture).
- Vietnamese text on the screen and in the editor.

## Measured (Apple M1, VirtualBox 7.2.22)

See `docs/perf/v0.1.md` for all numbers and the comparison with a minimal Linux.

| | Budget | Measured |
|---|---|---|
| OVA file | ≤ 20 MB | 1.7 MB |
| Start to the login screen | ≤ 5 s | 1.6 s |
| RAM at the login screen | ≤ 24 MB | 18.8 MB |
| RAM with Terminal, Text Editor and File Manager open | ≤ 64 MB | 32 MB |
| Mac CPU while idle: seOS's share | ≤ 2 % of a core | 0.3 % |
| Mac CPU while idle: the whole VM | | 5 % (most of it VirtualBox redrawing its screen; see Known limitations) |
| Key to screen / opening an application | ≤ 16 ms / ≤ 200 ms | 1 ms / 4-9 ms |
| TCP download through NAT | ≥ 20 MB/s | 87 MB/s |
| System processes / our own code / dependencies | 5 / ≤ 50,000 lines / ≤ 20 | 5 / 22,547 / 12 |

Compared with Alpine Linux 3.24 on the same machine (QEMU, UEFI, 256 MB): from the firmware to the login prompt in 0.12 s against 2.95 s; 26.5 MB of RAM in use with the graphical desktop, against 23 MB for Alpine's text console; a 1.7 MB download against 89 MB.

## Known limitations

- The screen size is fixed (1920 × 1080 by default, `/etc/ui`); it does not follow the VirtualBox window (no Guest Additions). Use View → Scaled Mode.
- No Guest Additions, no IOMMU, one CPU.
- Apple Silicon Macs only. An x86_64 version for Windows and Linux PCs is planned for phase 2.
- VirtualBox for ARM is still new.
- HTTPS is not supported (`fetch` speaks HTTP only).
- Each program has one window; a restart of the `ui` service closes all windows.

- Idle, the VM costs the Mac about 5 % of a core. seOS's own part is 0.3 %; the rest is VirtualBox, which redraws the whole 1920 × 1080 screen 50 times a second for its `QemuRamFB` display (ADR-28).
- Keep the VM's serial port off, or set it to **Raw File** to collect a log. The *Disconnected* mode hangs VirtualBox's firmware before seOS starts.
- Tested on an Apple M1 with VirtualBox 7.2.22 only. Other Apple chips and VirtualBox versions are expected to work but are not yet verified.
- Timers (sleep, key repeat) have 10 ms steps.
