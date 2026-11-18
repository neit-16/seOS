# ADR-31: IPv6 dual stack in `net`, and what smoltcp lacks

**Status:** Accepted.

## Context
This adds IPv6 beside IPv4. `net` uses smoltcp 0.14 (ADR), whose IPv6 support is partial. The project does not fork its dependencies.

## Decision

### Addresses
- **Link-local:** `fe80::/64` from the MAC address (EUI-64).
- **SLAAC:** from routers' advertisements (smoltcp `proto-ipv6-slaac`).
- **Loopback:** `::1/128`.

### DNS over IPv6
- smoltcp does not read RDNSS (RFC 8106), so `net` reads it itself.
- A raw ICMPv6 socket receives copies of routers' advertisements, and `net` takes the DNS server from option 25.
- Both stacks' DNS servers are given to smoltcp's resolver.

### Name resolution
- `RESOLVE` asks AAAA first, when the machine has an IPv6 address beyond link-local and loopback, then A.
- The answer lists every address, IPv6 first.

### Happy eyeballs (RFC 8305), in `net`
- `TCP_CONNECT` takes up to 8 addresses. `net` starts the next attempt 250 ms after the last one, or at once if every attempt so far failed.
- The first connection established wins; the others are aborted.
- `libos::net::TcpStream::connect_host` sends every address it resolved.
- This lives in `net` because `net` is already event-driven. A program would need a non-blocking connect and `poll` for the same.

### Loopback over IPv6 (completes ADR-30's loopback)
- For neighbour solicitations about our own addresses, the device answers itself, with a neighbour advertisement it builds and puts in its receive queue. smoltcp never answers for `::1`, because it skips the loopback address's solicited-node group.
- While frames are going out, at most every 20 s, the device puts gratuitous ARP and neighbour advertisements for our own addresses in its receive queue. They keep those addresses in smoltcp's neighbour cache.
  - The reason: smoltcp lets the whole cache discover only one new address a second, which delayed the first packet to `127.0.0.1` or `::1` by a second.
  - When the network is idle, nothing wakes up.

### ICMP
- **Errors:** raw ICMP and ICMPv6 sockets see "port unreachable" errors. A UDP socket whose last peer sent one fails its next receive with `Refused`, like a connected UDP socket on Linux.
- **Ping replies:** smoltcp answers other machines' pings (`auto-icmp-echo-reply`), which seOS did not do before.

### Fragments
- **IPv4:** fragments are sent and received (8 KiB buffers; they live inside `Interface`, which is now on the heap). `net`'s setup runs in its own stack frame.
- **IPv6:** fragments are only received.

### The stack runs again at once
`net` runs the stack again at once when:
- looped frames are waiting;
- smoltcp asks for it (fragments: one per run);
- the last poll of a run changed a socket (data that arrived through loopback).

## What smoltcp 0.14 lacks, and what we do about it

| Missing | Effect | Here |
|---|---|---|
| IPv6 fragments sent (`IPv6 fragmentation support is unimplemented. Dropping.`) | Datagrams over 1452 bytes on IPv6 are dropped | UDP over IPv6 above 1452 bytes is refused with `TooLarge`; `ping -s` stops at 1452 (IPv6) |
| ICMPv4 fragments: `Icmpv4Repr::emit` fills the checksum over the whole fragmenter buffer (8 KiB), not the packet | The checksum is wrong as soon as a smaller packet follows a larger one | `ping -s` stops at 1472 (no fragments) |
| RDNSS | No IPv6 DNS from routers | Read from a raw socket |
| Path MTU discovery | TCP cannot shrink its segments on "packet too big" | None (TCP's MSS follows the interface MTU, 1500). Upstream issue to file |
| Answers for `::1`'s solicitation | `::1` unreachable | The device answers |
| `127.0.0.2` and the rest of `127/8` | Only `127.0.0.1` answers | As is |

These go upstream to smoltcp as issues or patches. When they are fixed, the limits above can go.

## Consequences
- On QEMU, the guest gets `fec0::…` addresses (SLAAC), the IPv6 DNS server `fec0::3`, and reaches the IPv6 Internet through the host: `fetch https://example.com` connects over IPv6.
- VirtualBox's default NAT has no IPv6, so only link-local addresses there, and everything goes over IPv4.
- `net` grows by about 30 KB.
- `NetInfo` holds 4 IPv6 addresses and the IPv6 DNS server.
