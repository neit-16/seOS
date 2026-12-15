# The network

seOS gets its address by DHCP when it starts, then sets its clock from the Internet (needed to check HTTPS certificates). In VirtualBox and QEMU its address is `10.0.2.15`, and the Mac is `10.0.2.2`.

## Reach seOS from the Mac

| On the Mac | Reaches |
|---|---|
| `ssh -p 2222 alice@localhost` | SSH |
| http://localhost:8080 | The web server (port 80 in seOS) |
| https://localhost:8443 | The HTTPS server |

In the VirtualBox image, only the Mac itself can use these ports, not other machines on your network. (With `cargo xtask run` on QEMU, ports 8080 and 8443 are open to your network too.)

## Commands

| Command | Does |
|---|---|
| `ifconfig` | Address, gateway, DNS, packet counts |
| `ping [-c N] host` | Checks that a host answers. Ctrl+C stops. |
| `fetch url` | Downloads a web page, like `curl` (see below) |
| `nc [-l] [-u] [host] port` | Sends and receives raw TCP (or UDP with `-u`). `-l` waits for a connection. |
| `ss [-l] [-a]` | Open connections (`-l`: listening, `-a`: all) |
| `ip addr`, `ip route` | Addresses and routes, as on Linux. Root can add and remove them. |
| `hostname [name]` | The machine's name. Others on the network reach it as `<name>.local`. |
| `httpd [--tls] [port] [dir]` | A small web server for a folder (default `/var/www`, port 80) |
| `dig name [type]` | Asks DNS directly (A, AAAA, MX, TXT, ...) |
| `traceroute host` | The routers on the way to a host |
| `capture [-c N] [-w file.pcap] [filter]` | Root: shows packets, or saves them for Wireshark |
| `netperf -s`, `netperf -c host` | Measures network speed between two machines |

Examples:

```
/root> ping -c 3 8.8.8.8
/root> fetch https://example.com | grep title
/root> fetch -o page.html https://example.com
/root> dig example.com MX
```

### fetch

| Option | Does |
|---|---|
| `-o file` | Saves to a file instead of the screen |
| `-C - -o file` | Resumes a download that stopped |
| `-d data`, `-d @file` | Sends data (POST) |
| `-X method` | Uses another method (PUT, DELETE, ...) |
| `-H 'Name: value'` | Adds a header |
| `-I` | Shows only the headers |
| `--cacert ca.pem` | Also trusts the authorities in this file |
| `-v` | Shows timing and speed |

`fetch` follows redirects, and uses `http_proxy` and `https_proxy` when they are set. HTTPS certificates are always checked; there is no way to skip the check.

## SSH

`sshd` starts with the system. Log in with your password, or with a key.

**Use a key** (recommended): put your public key line in `~/.ssh/authorized_keys` on seOS:

```
/root> mkdir /root/.ssh
/root> echo 'ssh-ed25519 AAAA… you@mac' > /root/.ssh/authorized_keys
```

**Copy files** with `scp` or `sftp` from the Mac:

```
mac$ scp -P 2222 app.wasm root@localhost:/tmp/
mac$ scp -P 2222 root@localhost:/var/log/sshd.log .
```

Good to know:
- The first time you connect, compare the host key with `/etc/ssh/ssh_host_ed25519_key.pub` on seOS.
- Three wrong passwords end the connection. Every attempt is logged (`logs | grep sshd:`).
- An account that must still change its password does that at the console first.
- `/tmp` holds 2 MiB. For bigger uploads, set `tmp_kib=` in `/etc/fs`.
- `ssh-keygen -t ed25519 -N ''` makes a key on seOS.
- Not supported yet: port forwarding, and an `ssh` client on seOS.

## The HTTPS server

`httpd --tls` starts with the system, on port 8443. The first time, it makes a self-signed certificate (`/etc/ssl/httpd.pem`).

Your browser will warn once that the certificate is self-signed. To trust it with curl instead:

```
/root> nc 10.0.2.2 9000 < /etc/ssl/httpd.pem     # on the Mac first: nc -l 9000 > httpd.pem
mac$ curl --cacert httpd.pem https://localhost:8443/
```

To make a new certificate (for example after renaming the machine): delete `/etc/ssl/httpd.pem` and `/etc/ssl/httpd.key`, then `kill httpd`. It restarts by itself.

## The firewall

New connections from outside are blocked, except:
- SSH (22), the web servers (80, 8443), mDNS and ping.

Replies to what seOS sent always pass.

The rules are in `/etc/firewall`. The first rule that matches decides:

```
in = deny                           # block new incoming connections
out = allow                         # allow everything going out
log = on                            # log blocked packets
allow = in tcp port 80
allow = in tcp port 22 from 10.0.2.0/24
deny = out tcp port 25 uid 1001     # bob may not send mail directly
```

| Command (root) | Does |
|---|---|
| `fw list` | Shows the rules and how often each matched |
| `fw allow in tcp port 81` | Adds a rule and applies it |
| `fw deny …` | The same, to block |
| `fw reload` | Applies `/etc/firewall` after you edit it. A mistake is reported, and the old rules stay. |

### Filter plugins

A plugin is a packet filter written as a WebAssembly app. It sees every packet and decides: pass, drop, or pass and log.

```
/root> fw plugin load /usr/share/wasm/netfilter/block.wasm /etc/fw/blocked.txt
```

| Command (root) | Does |
|---|---|
| `fw plugin load plugin.wasm [config]` | Starts a plugin (one at a time) |
| `fw plugin load --fail closed …` | If the plugin fails, drop packets instead of passing them |
| `fw plugin unload` | Stops it |
| `fw plugin list` | Shows its counts |

Examples in `/usr/share/wasm/netfilter`:
- `block.wasm`: blocks the networks listed in a file;
- `ratelimit.wasm`: limits the packets per second from each address;
- `count.wasm`: logs traffic counts.

If a plugin crashes or is too slow, packets pass and the network keeps working.

## Settings

All of these are edited as root. Apply them with `svc restart net`.

**A fixed address**, in `/etc/network`:

```
address = 192.168.56.10/24
gateway = 192.168.56.1
dns = 192.168.56.1
```

Without this file, seOS uses DHCP. The same file can set time servers: `ntp = <host>`, or `ntp = off`.

**DNS servers**, in `/etc/resolver`:

```
nameserver = 1.1.1.1
search = example.lan
```

**Host names**, in `/etc/hosts`: one `address name` per line, checked before DNS.

## IPv6

seOS supports IPv6. QEMU's network has it. VirtualBox's default NAT does not: use "NAT Network" or "Bridged" to get IPv6.

In a URL, put an IPv6 address in brackets: `fetch http://[fec0::2]:8080/`.

## Several network cards

seOS supports up to 4 cards: `eth0`, `eth1`, and so on. Each gets its address by DHCP. The gateway and DNS come from `eth0`. IPv6 runs on `eth0` only.

## HTTPS errors

| `fetch` says | What to do |
|---|---|
| `certificate has expired` or `is not valid yet` | Check the clock with `date`. |
| `the system clock is wrong` | seOS could not get the time. Check the network, or set it: `date -s <seconds since 1970>`. |
| `certificate is for another name` | The address may be wrong, or someone is intercepting the connection. |
| `not from a trusted authority` | The site uses its own certificate. Add its authority: `fetch --cacert ca.pem …`. |

## For programmers

Programs use `libos::net` (sockets, much like `std::net`) and the `tls` crate for TLS. See [writing apps](../app-dev/getting-started.md).
