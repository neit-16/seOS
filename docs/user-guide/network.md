# The network

seOS gets its address by DHCP at start: on VirtualBox's default NAT, and on QEMU's user networking, it is `10.0.2.15`, the gateway (which is also the host) `10.0.2.2`, the DNS server `10.0.2.3` (QEMU) or the host's. HTTPS is not supported in this version.

| Command | Does |
|---|---|
| `ifconfig` | Link, MAC address, IP address and how it was set (DHCP or static), gateway, DNS, packet counts |
| `ping [-c N] <host>` | One echo request a second, with the round trip; Ctrl+C (or `-c N`) stops and prints the statistics |
| `fetch [-o file] http://host[:port]/path` | Downloads with HTTP/1.1 GET: the page to the screen, or to `file`. Prints the status (`fetch: HTTP/1.1 200 OK (577 bytes)`) and follows up to 5 redirects. `https://` URLs say so: not supported yet |
| `httpd [port] [dir]` | A small web server for the files of `dir` (default `/var/www`, which has an `index.html`) on `port` (default 80, root only below 1024). One line per request; Ctrl+C stops it |

Examples:

```
/root> ping -c 3 8.8.8.8
/root> fetch http://example.com | grep title
/root> fetch -o page.html http://example.com
/root> httpd 80
```

## Seeing seOS's web server from the host

- **QEMU** (`cargo xtask run`): guest port 80 is the host's port 8080. Run `httpd 80` as root, then open `http://localhost:8080/` in a browser on the host.
- **VirtualBox:** `cargo xtask vbox-create` and `vbox-run` set a NAT port forward from the host's 8080 to the guest's 80 (*Settings → Network → Port Forwarding*, rule `http`). Same address.

## Static address

Create `/etc/network` (as root) and restart the network service (`svc restart net`):

```
address = 192.168.56.10/24
gateway = 192.168.56.1
dns = 192.168.56.1
```

`address = dhcp` (or no file) means DHCP.

## Programs

Programs use `libos::net`: `TcpStream::connect`, `TcpListener::bind` and `accept`, `UdpSocket`, `resolve(host)`, with timeouts (`docs/app-dev/getting-started.md`, `docs/ipc/net.md`). Their sockets close when they end.
