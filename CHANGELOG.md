# Changelog

## Unreleased — copying files over SSH

- `scp` and `sftp` from the Mac.
  - `sshd` runs `sftp-server` (SFTP v3) as the user who logged in, so permissions apply.
  - Measured: 48 MiB up at 24–25 MB/s, down at 23–24 MB/s; the checksums match.
- `ssh-keygen -t ed25519` makes OpenSSH key files; `ssh-keygen -l` prints a fingerprint.
- `/tmp` holds 2 MiB by default (`tmp_kib=` in `/etc/fs`); `fs`'s memory budget is 8 MiB.
- Pipes hold 64 KiB.
- `net` sends frames without waiting for the card after each one (`VirtIONetRaw`): TCP through NAT 65 → 86 MB/s, SFTP downloads 18 → 24 MB/s.
- `libos::fs::File::open_flags`.
- Fixed:
  - every password check after `sshd`'s first failed: Argon2's 8 MiB was allocated anew each time;
  - SSH channels used 1000-byte windows (third `sunset` patch);
  - `init`'s spawn/exit leak self-test counted memory another server took meanwhile as a leak.
- `test` and `vbox-test` give the demo session 10 minutes (was 120 s, which the SFTP steps passed); a timeout names the limit.
- Tests: SFTP up and down, `sftp -b`, permissions by user, the `/tmp` limit, the host reading seOS's key, garbage to the SFTP subsystem. `ssh`/`scp`/`sftp` in tests are stopped after 180 s.

## pseudo-terminals and `sshd`

- `sshd` (ADR-33) is a daemon on port 22, using `sunset` with RustCrypto.
  - Logins by password (Argon2id) or by ed25519 key (`~/.ssh/authorized_keys`).
  - Every session gets a pseudo-terminal: Ctrl+C, `edit`, line editing.
  - `ssh host cmd` gets the command's exit status.
  - 3 failed tries end the connection; attempts are in the system log.
  - Host key in `/etc/ssh`.
  - QEMU and VirtualBox forward host port 2222.
- Pseudo-terminals in `ui` (`PTY_*`), `libos::pty`, and `poll` on a master.
- `shell -c 'line'`.
- `sunset` is patched (`vendor/sunset`, `docs/deps.md`): it dropped a command's output after the client's EOF, and could not send an exit status.
- Crate `accounts`, shared by `login` and `sshd`.
- `cargo xtask fuzz-ssh <secs>`, and `cargo xtask run --platform vbox --selftest`.
- Fixed:
  - VirtualBox showed `link down` (its link status is valid only once the card is set up);
  - `df` printed the number of 4 KiB blocks as KiB;
  - latency METRIC lines appeared on the console of normal builds;
  - System Info's version said "earlier";
  - `sshd` kept running after `net` restarted, with a dead listener.
- Budgets: 32 dependencies; no limit on lines of code.

## firewall, HTTPS server, daemons

- The firewall (ADR-32):
  - `/etc/firewall` has defaults per direction and `allow|deny = in|out proto [port] [from|to net] [uid]` rules;
  - new inbound connections are blocked by default, except 80, 8443, mDNS and ping;
  - answers to what we sent, DHCP, ICMP errors, NDP and loopback always pass;
  - `out` rules are checked per call and can name a user (`NotPermitted`);
  - blocked packets are logged, at most 10 lines in 10 s;
  - `fw list|reload|allow|deny` manages it.
- `httpd` is its own program `/bin/httpd`, with `--tls`: HTTPS on 8443 with a self-signed ECDSA P-256 certificate it makes at the first start (`/etc/ssl/httpd.pem`, key `/etc/ssl/httpd.key` root only). New crates `x509` (the DER encoder) and `firewall`; the `tls` crate gains its server side.
- Daemons:
  - `/sbin/svcd` (started by the login screen at boot) runs the `[daemon …]` blocks of `/etc/services` and starts them again when they end (backoff, the 5th end in a minute stops it);
  - their output goes to `/var/log/<name>.log`;
  - `httpd --tls` is one by default;
  - `svc list` shows them;
  - `init::WAIT` takes `ANY_CHILD`.
- `kill` takes a program name.
- The whole user interface is in English: the login screen, taskbar, power menu, Text Editor, File Manager, System Info, Paint and dialogs. The login screen thanks the seL4 developers.
- Fixed: on VirtualBox, `ifconfig` said `link down`; the card has no link status (VIRTIO_NET_F_STATUS), and the link is now taken as up.
- Fixed: `svcd` printed a killed daemon's status as a raw number.

## diagnostics, `fetch` like `curl`

- New commands: `dig` (DNS straight to a server), `traceroute` (UDP or ICMP, `-6`), `capture` (root; pcap files `tcpdump -r` reads), `netperf` (TCP and UDP speed, loss, jitter).
- `fetch`: `-X`, `-d data|@file`, `-H`, `-I`, `-C -` (resume with `Range`), `http_proxy`/`https_proxy` (`CONNECT`), up to 20 redirects.
- `net`: `DNS_SERVERS`, `TRACE`, `CAPTURE`, `CAPTURE_READ`; the `tls` crate's `TlsStream::over` (TLS over a connection already made).

## network configuration

- `ip addr|link|route|neigh`, `ip addr|route add|del`; `hostname`.
- `/etc/hosts`; `/etc/resolver` (nameservers, search domains, timeout); a resolver cache that keeps answers for their TTL and follows CNAMEs (crate `dns`).
- mDNS: `<hostname>.local` answers on the network; `.local` names are asked by mDNS.
- DHCP: MTU, NTP servers and domain read, the host name sent; pulling and plugging the cable starts DHCP again.
- The clock is synced every hour, slewed (0.5 ms a second) when it is at most 0.5 s off.

## IPv6

- IPv6 beside IPv4: link-local, SLAAC, `::1`, DNS from routers (RDNSS), AAAA, happy eyeballs (RFC 8305) for every connection by name; `ifconfig` shows `inet6` (ADR-31).
- `ping -6`, `-s`, `-t`; seOS answers pings.
- IPv4 fragments sent and received (UDP datagrams up to 8 KB); IPv6 fragments received.
- UDP reports "port unreachable" as `Refused`.
- `fetch` takes IPv6 addresses in URLs; `fetch -v` shows the address it connected to.
- Fixed: data arriving through loopback could wait for the next network event (up to the call's timeout); the first packet to a new loopback address waited a second.
- `cargo xtask run --fresh`: a new disk first.

## the socket API, `poll`, loopback

- `libos::poll`: wait for several sockets, pipes and stdin at once, with a timeout, without polling (ADR-30). Non-blocking sockets.
- Loopback: `127.0.0.1` and `localhost` (and the machine's own address) reach this machine.
- Sockets take `SocketAddr` (IPv6-ready); `local_addr`, `peer_addr`, `shutdown`, `set_nodelay`, `set_keepalive`.
- New commands: `nc` (TCP/UDP client and server), `ss` (open sockets).
- Ctrl+D on an empty console line ends input.
- The shell runs `cmd &` in the background.

## HTTPS

- `fetch https://…`: TLS 1.3 and 1.2 (rustls with ring), with the server's certificate checked against Mozilla's trusted authorities; `--cacert` adds a CA, nothing skips the check. `fetch` is now its own program, `/bin/fetch` (ADR-29).
- The clock: `net` sets it once by SNTP after the network is up (`time.cloudflare.com`, `pool.ntp.org`, `time.google.com` in turn; `ntp =` in `/etc/network`). `date` shows its source; root sets it with `date -s`.
- `crates/tls`: TLS for programs.
- Fixed: `fs` gave file times from its own start, not the clock's; a restart of `devices` lost a clock set since boot.

## 0.1.0 — MVP (2026-11)

The first release, for VirtualBox 7.2+ on Apple Silicon Macs, as one OVA file.

- the build (`cargo xtask`), seL4 booting on QEMU and VirtualBox ARM.
- the resource manager (`init`): memory, capability slots, the device tree.
- processes and threads, ELF programs, faults that end only the faulting process.
- IPC with handles, the runtime (`libos`), the console (`ui`).
- the shell, power off and restart, the power button.
- PCIe, the NVMe disk, ext2, a two-partition boot disk (UEFI).
- programs on the disk, pipes and redirection, coreutils, the editor.
- users, login, permissions, capability isolation, the service manager.
- networking: DHCP, DNS, TCP/UDP sockets, ping, fetch, httpd (M1 demo, text mode).
- USB: xHCI, keyboard and tablet.
- the screen (`ramfb`), compositor, graphical console with Vietnamese text.
- the desktop: login screen, windows, taskbar, Terminal, Text Editor, File Manager, System Info.
- stability, the OVA, measurements, documentation.

### Fixed

- seOS starts on a VM whose serial port is off (VirtualBox then has no PL011 and moves the RTC, GPIO and PCIe interrupts; ADR-27).
- The VM no longer waits 5 seconds in the firmware's boot menu (the OVA's UEFI variables set the timeout to 0).
- `/tmp`: after a file there was deleted, later writes to `/tmp` could fail with "no space" (its space count went below zero). Found by the stress test.
- The port forward for `httpd` listens on the Mac's 127.0.0.1 only.
- A request shorter than its three words was not refused: the server read words left over from an earlier message (possibly another program's), and the call could wait forever. Such requests now get `BadRequest`. Found by the fuzz test.
- Only the session `login` starts may take the desktop; before, any program of the user could, if it asked before `/bin/session` did.
- The kernel ticks every 10 ms instead of 2 ms: the idle VM costs the Mac 5 % of a core instead of 8 %, most of the rest being VirtualBox redrawing its ramfb screen (ADR-28).
- A program can no longer flood the system log through its faults or refused requests: at most 20 such lines a second, the rest counted.
