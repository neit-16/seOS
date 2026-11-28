# The `net` protocol

`net` (ADR-24) is the network card's driver and the TCP/IP stack (smoltcp) in one process. It serves sockets over the handle protocol (`docs/ipc/handle.md`, ADR-9). Every program has `CAP_NET` (badge = its process index and uid) and an 8 KiB session region shared with `net` at `SHM_NET`. Constants are in `abi::net`; programs use `libos::net` (and `libos::sys::{ping, net_info}`) rather than this protocol.

## Sockets are handles

A socket is a number in a table `net` keeps, at most 64 for all clients together. The client is identified by the badge (ADR-6), so a client can only use its own sockets. When a program ends, `init` sets its bit in `NetPage::ended` and signals `net` (`NOTIFY_CLIENTS`), which closes its sockets and forgets its waiting calls.

`read`, `write` and `close` work as for files: `read` (word 1 = handle, `offset`, `len` in the session region) waits until data arrives and returns how much, 0 once the peer closed its side; `write` waits while the connection's send buffer is full and returns how much it took. `close` of a TCP connection sends what is left and a FIN in the background (at most 10 s).

## Control codes

Addresses are `abi::SockAddr`s in the session region: `family` 4 or 6, `port`, `scope`, 16 bytes of address (IPv4 in the first 4). IPv6 since ADR-31.

| Code | Arguments | Reply |
|---|---|---|
| `TCP_CONNECT` 1 | `offset` = how many `SockAddr`s from offset 0 (0: one; at most 8); `len` = timeout in ms (0: 10 s). Happy eyeballs: the next address 250 ms after the last started, or at once when all so far failed | the handle once one connected; `Refused`, `TimedOut` |
| `TCP_LISTEN` 2 | `offset` = port (below 1024: uid 0 only) | a listening handle; `Exists` if the port is taken |
| `ACCEPT` 3 | `len` = listening handle | the new connection's handle when a client connects; its `SockAddr` at offset 0 |
| `UDP_BIND` 4 | `offset` = port (0: any free; below 1024: uid 0) | a UDP handle |
| `SEND_TO` 5 | the destination `SockAddr` at offset 0, the data from `DATA` (24); `len` = handle << 32 \| bytes | bytes sent |
| `RECV_FROM` 6 | `len` = handle << 32 \| room | the datagram's length; the sender's `SockAddr` at offset 0, the data from `DATA` |
| `RESOLVE` 7 | host name at offset 0, `len` bytes | how many addresses: `SockAddr`s from offset 0, IPv6 first (AAAA when this machine has a routable IPv6 address, then A; an IPv4 or IPv6 address as is); `NotFound` |
| `PING` 8 | a `SockAddr` at offset 0 (IPv4 or IPv6); `len` = sequence number \| payload bytes << 16 (at most 1472, IPv6 1452) \| hop limit << 32 (0: 64) | the round trip in µs; `TimedOut` after 5 s; `TooLarge` |
| `INFO` 9 | — | an `abi::NetInfo` at offset 0: MAC, link, address, prefix, gateway, DNS, how it was set, packet counts; up to 4 IPv6 addresses with prefix lengths, the IPv6 DNS server |
| `SET_TIMEOUT` 10 | `offset` = ms (0: none), `len` = handle | later `read`s, `accept`s, `recv_from`s on it fail with `TimedOut` after that long |
| `SET_OPTION` 11 | `offset` = value, `len` = option << 32 \| handle | 0. Options: `NODELAY` 1 (TCP, 1 = no Nagle), `KEEPALIVE` 2 (TCP, interval in ms, 0 = off), `NONBLOCK` 3 (1: calls that would wait answer `WouldBlock`) |
| `SHUTDOWN` 12 | `offset` = `READ` 1 \| `WRITE` 2, `len` = TCP handle | 0. `WRITE` sends the FIN, reading goes on; `READ`: later reads return 0 |
| `LOCAL_ADDR` 13, `PEER_ADDR` 14 | `len` = handle | 0; the `SockAddr` at offset 0 (`NotFound` if it has none) |
| `SOCKETS` 15 | — | how many: `abi::SockInfo` records from offset 0 (kind, TCP state 0 closed .. 4 established .. 10 time-wait, owner's process index, local and remote address); for `ss` |
| `IFACES` 16 | — | how many: `abi::IfInfo` records from offset 0 (name, MAC, link, MTU, counters, up to 8 `IfAddr`: family, prefix, `ifaddr::*` flags, address); `ip link`, `ip addr` |
| `ROUTES` 17 | — | how many: `abi::RouteInfo` records (connected networks of our addresses, then the table's routes through gateways); `ip route` |
| `NEIGH` 18 | — | how many: `abi::NeighInfo` records (address, MAC, seconds since heard; learnt from ARP and NDP); `ip neigh` |
| `ADDR_ADD` 19, `ADDR_DEL` 20 | a `SockAddr` at offset 0 whose `port` is the prefix length | 0; root only; until `net` starts again |
| `ROUTE_ADD` 21, `ROUTE_DEL` 22 | destination `SockAddr` at 0 (`port` = prefix; 0 = default), gateway `SockAddr` at 24 | 0; root only; `Exists`, `NotFound` |
| `HOSTNAME` 23 | — | the length; the name at offset 0 |
| `SET_HOSTNAME` 24 | the name at offset 0, `len` bytes (1-63 letters, digits, `-`) | 0; root only (DHCP's option 12 and mDNS use it) |
| `DNS_SERVERS` 25 | — | how many: `SockAddr`s (port 53) from offset 0, in the resolver's order (`/etc/resolver`, DHCP, RDNSS); `dig`'s default server |
| `TRACE` 26 | a `SockAddr` at offset 0 (port 0: an ICMP echo, else a UDP probe to that port); `len` = hop limit | `kind << 48 \| µs`, kind `trace::HOP` 1 (time exceeded), `REACHED` 2 (echo reply or port unreachable), `UNREACHABLE` 3; who answered as a `SockAddr` at offset 0; `TimedOut` after 3 s. `traceroute` |
| `CAPTURE` 27 | an `abi::CaptureFilter` at offset 0 (protocol `capture::TCP` 1, `UDP` 2, `ICMP` 3, `ARP` 4, port, host; 0 fields match anything); `len` = 0 stops | 0; root only. Frames in and out of the card that match go into a 256 KiB ring (the oldest dropped when full), as pcap records (time, lengths, up to 1514 bytes) |
| `CAPTURE_READ` 28 | `offset` = how long to wait in ms | how many bytes of whole pcap records from `DATA`; 0 when none came in time; root only |
| `FW_LOAD` 29 | the text of `/etc/firewall` at offset 0, `len` bytes | how many rules; root only; `BadRequest` if it does not parse (`net` logs the line). The UDP flows stay (ADR-32) |
| `FW_LIST` 30 | — | the rules as text at offset 0 (defaults, one rule a line with its hits, blocked count); root only |
| `poll::ARM` 32 | `offset` = events (`READ` 1, `WRITE` 2), `len` = handle | what is ready now (`HUP` 4 too); if nothing, `net` signals the caller's `CAP_READY` once when something is (ADR-30) |

Reusing a port that was just closed is always allowed (`SO_REUSEADDR` is always on). A TCP socket is readable when data arrived or the peer closed its side, writable when its send buffer has room; a listening socket is readable when a connection is ready to `ACCEPT`; a UDP socket when a datagram waits.

Calls that wait (ADR-50) are answered `Pending`: the call becomes the client's one waiting call, `net` works on it, signals the client's ready notification when it is done, and gives the result to the same request asked again (`libos` does this; programs see a call that waits). Another request from the client gives the waiting one up. Calls made before the address is known (DHCP still running) wait for it within their timeout.

Errors: `BadHandle`, `NotPermitted` (low port, or the firewall's `out` rules:), `Exists`, `NoMemory` (no socket or TCP buffer left), `TooLarge`, `TimedOut`, `Refused`, `Closed`, `NotFound` (no network card, unknown host).

## Inside `net`

- **Card:** virtio-net (modern or transitional, PCI vendor 1af4), through the `virtio-drivers` crate: 64 descriptors per queue, interrupts (INTx), no polling. `net` maps the function's configuration page and BARs (`MAP_PCI`), takes its line (`PCI_IRQ`, possibly shared with the disk) and a 2 MiB DMA region.
- **Memory:** the DMA region holds the virtqueues and 160 bounce buffers of 2 KiB (384 KiB), then the TCP buffers: 52 chunks of 16 KiB + 16 KiB (one per TCP socket, listening sockets included). Everything is fixed at start: `net` uses about 2.6 MB (budget 4 MB).
- **Stack:** smoltcp 0.14 with IPv4, ARP, ICMP, UDP, TCP, DHCP and DNS. Settings from DHCP, or static from `/etc/network`:

  ```
  address = 10.0.2.15/24     # or: dhcp (the default)
  gateway = 10.0.2.2
  dns = 10.0.2.3
  ntp = time.cloudflare.com pool.ntp.org time.google.com   # the default; or: off
  ```

- **Clock (ADR-29):** once an address is set, `net` asks for the time once by SNTP, one server of `ntp` per attempt in turn (UDP 123; a random transmit time the answer must echo; tries after 5, 10, 20, 40 s), then sets `devices`' clock (`SET_WALL_CLOCK`) and logs `net: time from <server> (<address>); the RTC was N s off`. No answer: the RTC's time stays.
- **Resolver (crate `dns`):** `RESOLVE` goes to `net`'s own resolver, over UDP:
  - **Servers:** `/etc/resolver`'s `nameserver`s first, then DHCP's (or static), then the routers' IPv6 one; at most 3. Each is asked in turn, twice, with `timeout` (2 s).
  - **Names:** a name without a dot is tried with each `search` domain (`/etc/resolver`, then DHCP's option 15) first. CNAMEs are followed.
  - **Cache:** 128 names, each kept for its TTL (5 s to a day); "no such name" is kept 30 s; emptied when the servers change.
  - **This machine:** its own name and `<name>.local` answer at once with its addresses.
  - **`.local`:** asked by mDNS to 224.0.0.251 from an ordinary port, a "legacy unicast" query that responders answer directly.
  - `/etc/hosts` is read by `libos` before asking `net`, as libc does on Linux.
- **mDNS responder:** port 5353 in 224.0.0.251 and ff02::fb. Questions for `<hostname>.local` (A, AAAA, ANY) are answered with this machine's addresses (TTL 120): to the group for a 5353 asker, to the asker otherwise.
- **DHCP:**
  - asks for MTU (26), NTP servers (42) and the domain (15), and sends the host name (12);
  - the MTU sets the interface's;
  - NTP servers go first in the clock's list.
- **Link:** the card's "configuration change" interrupt reports the cable. When it comes back, DHCP starts again (`net: eth0 link up`).
- **Clock:**
  - synced at start, then every hour;
  - an error up to 0.5 s is slewed by `devices` at 0.5 ms a second (`ADJUST_WALL_CLOCK`); a larger one is set at once.
- **TLS** is not in `net`: programs carry it (`crates/tls`, ADR-29) over ordinary TCP sockets.

- **Timers:** after every event, `net` asks `devices` for one alarm (`ALARM`, `len` = 1) at smoltcp's next deadline or the next call timeout, if that is sooner than the alarm already asked. An idle network has no deadline and no wake-up.
- **IPv6 (ADR-31):** link-local from the MAC, SLAAC, `::1`; the DNS server from routers' advertisements (RDNSS, read from a raw ICMPv6 socket); IPv4 fragments sent and received, IPv6 fragments received. `net` answers pings (smoltcp's `auto-icmp-echo-reply`).
- **Loopback:** the interface also has `127.0.0.1/8`, after its real address (smoltcp takes the first address as the source for other networks). Frames to its own MAC address, and ARP requests for its own addresses, never reach the card: the device puts them back in its receive queue, and `net` runs the stack again until none are left. So `127.0.0.1`, `localhost` and the machine's own address reach this machine, with all of TCP's behaviour. Measured: 569 MB/s on QEMU.
- **Restart:** if `net` ends, the service manager starts it again from `/sbin/net` (which `fs` sends); calls it owed end with `Closed`, and old handles fail (`libos` reports `Closed`).
