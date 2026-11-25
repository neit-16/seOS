# The network

seOS gets its address by DHCP at start: on VirtualBox's default NAT, and on QEMU's user networking, it is `10.0.2.15`, the gateway (which is also the host) `10.0.2.2`, the DNS server `10.0.2.3` (QEMU) or the host's. Once it has an address it sets its clock from the Internet (`time.cloudflare.com`, else `pool.ntp.org` or `time.google.com`), so that certificates can be checked.

| Command | Does |
|---|---|
| `ifconfig` | Link, MAC address, IP address and how it was set (DHCP or static), gateway, DNS, packet counts |
| `ping [-4] [-6] [-c N] [-s bytes] [-t ttl] <host>` | One echo request a second, with the round trip; Ctrl+C (or `-c N`) stops and prints the statistics. `-6`/`-4`: the host's IPv6 or IPv4 address; `-s`: payload bytes (at most 1472, IPv6 1452); `-t`: hop limit |
| `fetch [-v] [-I] [-X method] [-d data\|@file] [-H 'Name: value'] [--cacert ca.pem] [-o file [-C -]] <url>` | Downloads `http://` or `https://` URLs with HTTP/1.1: the page to the screen, or to `file`. Prints the status (`fetch: HTTP/1.1 200 OK (577 bytes)`) and follows up to 20 redirects. `-X`: the method; `-d`: a body (POST unless `-X`; `@file` reads it from a file); `-H`: an extra header (repeatable); `-I`: HEAD, the headers to the screen; `-C -`: carry on a download into the `-o` file where it stopped (`Range`). `http_proxy` and `https_proxy` (`export https_proxy=host:port`) send requests through a proxy (HTTPS with `CONNECT`). HTTPS checks the server's certificate against Mozilla's list of trusted authorities, and `--cacert` adds the ones in a PEM file (a company's own CA, for example); there is no way to skip the check. `-v`: the time to connect and the download speed |
| `nc [-l] [-u] [-v] [-w seconds] [host] port` | Sends what you type (or stdin) over TCP (`-u`: UDP) and prints what comes back, both at once. `-l` waits for one connection on `port`. Ctrl+D on an empty line (or the end of stdin) ends your side |
| `ss [-t] [-u] [-l] [-a]` | Open sockets: protocol, state, local and remote address, process. Default: connections; `-l` listening; `-a` all |
| `ip addr` / `ip link` / `ip route` / `ip neigh` | Addresses (with `lo`), links (each card: `eth0`, `eth1`...), routes, neighbours, as on Linux. Root: `ip addr add|del 10.0.2.99/24`, `ip route add|del 192.0.2.0/24 via 10.0.2.2`, `ip route add default via …` (until `net` starts again; `/etc/network` keeps settings) |
| `hostname [name]` | The machine's name; root renames it (now, and in `/etc/hostname`). Other machines on the network can reach it as `<name>.local` (mDNS) |
| `httpd [--tls] [port] [dir]` | A small web server for the files of `dir` (default `/var/www`, which has an `index.html`) on `port` (default 80, or 8443 with `--tls`; root only below 1024). `--tls`: HTTPS with `/etc/ssl/httpd.pem`, a self-signed certificate made at the first start (below). One line per request; Ctrl+C stops it. Its own program, `/bin/httpd` |
| `dig [@server] name [type]` | Asks a DNS server straight (not through the cache; the resolver's first server by default): A, AAAA, CNAME, MX, TXT, NS, SOA, PTR, SRV, ANY. Prints the status (`NOERROR`, `NXDOMAIN`), the answer and authority records, the time and the server |
| `traceroute [-4] [-6] [-I] [-m hops] host` | The routers on the way: probes with hop limits 1, 2, … (UDP from port 33434; `-I`: ICMP echo), three a hop with their round trips, `*` when nothing answers, `!H` when unreachable. QEMU's NAT does not count hops (the destination answers at hop 1); VirtualBox's does, so the real routers show |
| `capture [-c N] [-t seconds] [-w file.pcap] [tcp\|udp\|icmp\|arp] [host addr] [port n]` | Root: the packets in and out of the card that match (filters joined with `and`), one line each, or into a pcap file for `tcpdump -r` or Wireshark (send it to the Mac with `nc`). Ctrl+C, `-c` or `-t` stops |
| `netperf -s [-u] [-p port]`, `netperf -c host [-u] [-p port] [-t seconds] [-b Mbit/s]` | Network speed: `-s` serves (port 5001), `-c` measures for `-t` seconds (10). TCP: Mbit/s on both sides; UDP (`-u`, at `-b` Mbit/s, 10): Mbit/s, datagrams lost, jitter. Its own protocol, not iperf3's |

Examples:

```
/root> ping -c 3 8.8.8.8
/root> fetch http://example.com | grep title
/root> fetch -o page.html http://example.com
/root> fetch https://example.com | grep title
/root> httpd 80
/root> nc 10.0.2.2 9000          # with `nc -l 9000` running on the Mac
/root> ss -a
/root> dig example.com MX
/root> traceroute -I 8.8.8.8
/root> capture -c 10 -w /root/a.pcap tcp     # then: nc 10.0.2.2 9000 < /root/a.pcap
/root> fetch -d 'name=seos' http://10.0.2.2:8000/form
/root> fetch -C - -o big.iso http://example.com/big.iso
```

`127.0.0.1`, `::1` and `localhost` are this machine (loopback), as are its own addresses.

## IPv6

seOS has IPv6 beside IPv4: a link-local address (`fe80::…`), and an address from the network's router (SLAAC) when there is one; `ifconfig` shows them as `inet6`. Names get IPv6 addresses too, and programs connect over IPv6 first, falling back to IPv4 after 250 ms. URLs take IPv6 addresses in brackets: `fetch http://[fec0::2]:18081/`.

- **QEMU** (`cargo xtask run`): its network has IPv6 (`fec0::/64`) and reaches the Mac's IPv6 Internet.
- **VirtualBox:** the default NAT has no IPv6: only the link-local address; everything else goes over IPv4. A "NAT Network" with IPv6, or "Bridged" on an IPv6 network, gives IPv6.

## Seeing seOS's web server from the host

- **QEMU** (`cargo xtask run`): guest port 80 is the host's port 8080. Run `httpd 80` as root, then open `http://localhost:8080/` in a browser on the host.
- **VirtualBox:** `cargo xtask vbox-create` and `vbox-run` set a NAT port forward from the host's 8080 to the guest's 80 (*Settings → Network → Port Forwarding*, rule `http`). Same address.

## The HTTPS server

`httpd --tls` runs at boot as a daemon (`/etc/services`, see `services.md`) on port 8443, which the host reaches as `https://localhost:8443/`:
- **QEMU:** `cargo xtask run` forwards 8443.
- **VirtualBox:** the port forward is named `https`.

At its first start it makes a self-signed certificate. `/etc/ssl/httpd.pem` is the certificate, which anyone may read. `/etc/ssl/httpd.key` is the private key, root only. The certificate is ECDSA P-256 and covers `localhost`, the host name, `<hostname>.local` and the machine's addresses.

A browser warns once that it is self-signed. To trust it instead, copy the certificate to the Mac and give it to curl:

```
/root> nc 10.0.2.2 9000 < /etc/ssl/httpd.pem        # with `nc -l 9000 > httpd.pem` on the Mac
mac$ curl --cacert httpd.pem https://localhost:8443/
/root> fetch --cacert /etc/ssl/httpd.pem https://localhost:8443/
```

Delete both files and restart `httpd` (`kill httpd`: `svcmgr` starts it again) to make a new certificate, for example after renaming the machine.

## SSH

`sshd` runs at boot as a daemon (`/etc/services`). It listens on port 22; the firewall allows it by default.
- **QEMU** (`cargo xtask run`): the host's port 2222 is the guest's 22.
- **VirtualBox:** the port forward is named `ssh`, also host port 2222.

```
mac$ ssh -p 2222 root@localhost                 # a shell on seOS
mac$ ssh -p 2222 root@localhost 'ls /bin | wc -l'
```

- **Passwords:** the same as at the login screen. An account that must still choose a new password does that at the console first.
- **Keys** (ed25519): put your public key line (`ssh-ed25519 AAAA… you@mac`) in `~/.ssh/authorized_keys` on seOS:
  ```
  /root> mkdir /root/.ssh
  /root> echo 'ssh-ed25519 AAAA… you@mac' > /root/.ssh/authorized_keys
  ```
- **The host key:** made at the first start. Its public line is in `/etc/ssh/ssh_host_ed25519_key.pub`, and it is printed in `/var/log/sshd.log`. Compare it with what your client shows the first time.
- **Failed logins:** three wrong passwords end the connection. Every attempt is in the system log (`logs | grep sshd:`).
- **Sessions:** every session gets a terminal: Ctrl+C, `edit` and the shell's line editing work. `ssh host cmd` returns the command's exit status.
- **Copying files:** `scp` and `sftp` from the Mac use SFTP.
  - Files are written as the user who logged in, so seOS's permissions apply.
  - `/tmp` holds 2 MiB by default; for larger uploads set `tmp_kib=` in `/etc/fs`.
  ```
  mac$ scp -P 2222 app.wasm root@localhost:/tmp/
  mac$ scp -P 2222 root@localhost:/var/log/sshd.log .
  mac$ sftp -P 2222 root@localhost
  ```
- **Keys made on seOS:** `ssh-keygen -t ed25519 [-f file] [-C comment] -N ''` writes OpenSSH's files (no passphrase yet); `ssh-keygen -l -f file.pub` prints a fingerprint.
- **Not yet:** port forwarding, and the `ssh`/`scp` client on seOS itself.

## The firewall

New connections from outside are blocked, except to the ports `/etc/firewall` allows. These are open by default:
- the web servers (80, 8443);
- mDNS (5353);
- ping.

These always pass:
- answers to what this machine sent (connections it opened, DNS, NTP);
- DHCP;
- ICMP errors;
- IPv6 neighbour discovery;
- loopback (`127.0.0.1`, `::1`).

```
in = deny                           # new inbound connections no rule allows
out = allow                         # what this machine may send without a rule
log = on                            # blocked packets in the log, at most 10 lines in 10 s
allow = in tcp port 80
allow = in tcp port 22 from 10.0.2.0/24
deny = out tcp port 25 uid 1001     # bob may not send mail directly
```

The first matching rule decides.
- **Words:** `in` or `out`; `tcp`, `udp`, `icmp` or `any`; `port N` (ours for `in`, theirs for `out`); `from`/`to` an address or network (IPv4 or IPv6); `uid N` (only `out`: packets coming in have no user).
- **Outbound:** a call the rules block fails at once with "permission denied".
- **Inbound:** a blocked packet is dropped without an answer, and logged as `net: fw: blocked in tcp from 10.0.2.2 to port 81`.

| Command (root) | Does |
|---|---|
| `fw list` | The rules in force, each with how many times it matched, and how many packets were blocked |
| `fw allow …`, `fw deny …` | Adds a rule at the end of `/etc/firewall` and loads it, e.g. `fw allow in tcp port 81` |
| `fw reload` | Loads `/etc/firewall` again after editing it. A mistake is reported with its line, and the rules in force stay |

### Filter plugins (ADR-44)

A plugin is a packet filter written in Rust or C and compiled to WebAssembly, loaded while the system runs. It sees every frame in (after the rules above) and out: its direction, length and first 128 bytes. It answers each one with pass, drop, or mark (pass and log).

| Command (root) | Does |
|---|---|
| `fw plugin load plugin.wasm [config]` | Starts the plugin and attaches it to `net`. It runs compiled (`/bin/aot`) when a signed `plugin.aot` is beside it, else interpreted. Its log: `/var/log/fw-plugin.log` |
| `fw plugin load --fail closed …` | The same, but if the plugin fails, the frames waiting for it are dropped rather than passed |
| `fw plugin unload` | Detaches it; the frames it held pass |
| `fw plugin list` | Its PID and counts: frames seen, passed, dropped, marked, and given the default |

`/usr/share/wasm/netfilter` holds the examples (source in `examples/wasm-netfilter`):

| Plugin | Config | Does |
|---|---|---|
| `block.wasm` | One network a line (`203.0.113.0/24`, `2001:db8::/32`) | Drops frames to and from those networks (a country's list blocks a country) |
| `ratelimit.wasm` | N (default 100) | At most N frames a second in from each address; the rest are dropped |
| `count.wasm` | none, or `mark tcp PORT` | Logs counts every 10 s of traffic; marks the TCP frames of that port |

```
/root> fw plugin load /usr/share/wasm/netfilter/block.wasm /etc/fw/blocked.txt
fw: plugin /usr/share/wasm/netfilter/block.wasm attached (pid 1041, aot)
```

If a plugin crashes, loops, or takes more than 100 ms over a batch, the frames it held pass (or, with `--fail closed`, are dropped). `net` logs it, and the network goes on; a plugin that ended is detached. Only one plugin is attached at a time. TCP measured about 6 % slower with `count` loaded.

## HTTPS errors

| `fetch` says | Means |
|---|---|
| `the server's certificate has expired` / `is not valid yet` | The site's certificate is out of date, or seOS's clock is wrong: check `date` |
| `the system clock is wrong; check it with date` | seOS's clock is before this release: the time could not be set (no Internet?). Root can set it: `date -s <seconds since 1970>` |
| `the server's certificate is for another name` | The certificate belongs to another site: the address may be wrong, or someone is in the middle |
| `not from a trusted authority (self-signed or unknown)` | Self-signed, or signed by a CA seOS does not know. For your own CA: `fetch --cacert ca.pem …` |

## The clock

`date` shows where the time came from: `ntp` (the Internet), `rtc` (the VM's clock, if the Internet did not answer) or `set by hand`. Other time servers, or none: `ntp = <host> [<host>...]` (tried in turn) or `ntp = off` in `/etc/network`.

## Names

- **`/etc/hosts`:** lines `address name alias…`, looked up before DNS.
- **`/etc/resolver`** (as root; `svc restart net` applies it):

  ```
  nameserver = 1.1.1.1     # up to 3, asked before DHCP's
  search = example.lan     # tried for names without a dot
  timeout = 2              # seconds per server
  ```

- **Names ending in `.local`** are asked on the local network (mDNS). This machine is `<hostname>.local`.

## Static address

Create `/etc/network` (as root) and restart the network service (`svc restart net`):

```
address = 192.168.56.10/24
gateway = 192.168.56.1
dns = 192.168.56.1
```

`address = dhcp` (or no file) means DHCP. The file may also hold `ntp = <host>` or `ntp = off`.

## Programs

Programs use `libos::net`: `TcpStream::connect` (a `SocketAddr`) or `connect_host(host, port)`, `TcpListener::bind` and `accept`, `UdpSocket`, `resolve(host)`, `local_addr`/`peer_addr`, `shutdown`, `set_nodelay`, `set_keepalive`, `set_nonblocking`, with timeouts; `libos::poll` waits for several sockets, pipes and stdin at once (`docs/app-dev/getting-started.md`, `docs/ipc/net.md`). Their sockets close when they end. TLS: the `tls` crate (`TlsStream::connect(host, port, &[], None)`, then `read`/`write_all`), which adds about 750 KB to a program (ADR-29).

## Several cards

Each network card is `eth0`, `eth1`... (up to 4, PCI cards first, then virtio-mmio ones on QEMU `virt`), each with its own driver process (`nic0`, `nic1`...). Every card gets its address by DHCP; the gateway, DNS servers, MTU and NTP servers come from `eth0`. A packet leaves on the card whose network holds its destination, otherwise on `eth0` (the default route). IPv6 runs on `eth0` only; `ifconfig` shows `eth0`, `ip addr` all cards.

On QEMU, `cargo xtask run` and `test` give the machine two cards: `eth0` (virtio-net-pci, 10.0.2.15, SSH at the host's port 2222) and `eth1` (virtio-mmio, 10.0.3.15, the host at 10.0.3.2, SSH at the host's port 2223).
