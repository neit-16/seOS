# ADR-32: the packet filter in `net`, `httpd --tls`, and daemons under `svcd`

**Status:** Accepted.

## Context
This protects the machine from inbound connections and runs a web service that is safe to expose:
- a firewall;
- an HTTPS server;
- daemons started at boot and restarted when they crash.

Constraints:
- `net` owns the network stack (ADR) and must never wait for `fs` once it holds the interrupt line it may share with the disk.
- `init` is the root task. It cannot read the disk, and it knows only the system services.
- No new host tools (P0), so there is no nmap.

## Decision

### Where the rules apply
- **Inbound rules are checked per received frame,** in the device layer (`Nic::receive`), before smoltcp sees the frame. Only packets that *open* something are judged:
  - a TCP SYN without ACK;
  - a UDP datagram that no flow we sent asked for;
  - an ICMP echo request.
- **Everything else passes:**
  - packets of open connections (smoltcp answers RST to strays);
  - ICMP errors and NDP;
  - DHCP's answers;
  - later IPv4 fragments (the first one decides);
  - loopback, which never reaches the device.
- **Outbound rules are checked per socket call:** `TCP_CONNECT` (each address of happy eyeballs), `SEND_TO`, `PING`, `TRACE`.
  - Only there is the caller known. Its uid comes from the badge (ADR-23), so `out … uid N` rules work.
  - A blocked call fails at once with `NotPermitted`, instead of timing out as a dropped SYN would.
- **UDP flows:** (local port, remote address, remote port), 256 at most, forgotten after 120 s. An answer from anyone is accepted for a flow sent to a multicast or broadcast address (mDNS, DHCP).

### Rules
- Crate `firewall`: `no_std`, no I/O, host tested.
- `/etc/firewall` has the defaults `in = deny`, `out = allow`, then `allow|deny = in|out proto [port] [from|to net] [uid]`. The first match wins.
- `net` reads the file once at start, before taking the interrupt line.
- `fw reload` reads it in the caller, checks it with the same crate, and hands the text to `net` (`FW_LOAD`).
- Blocked packets are logged at most 10 lines per 10 s, then "N more".

### HTTPS server
- The `tls` crate gains a server side, using rustls's unbuffered `UnbufferedServerConnection`. The record loop is shared with the client.
- The certificate is self-signed **ECDSA P-256**, not Ed25519 as first planned: browsers do not accept Ed25519 certificates for TLS.
- Crate `x509` writes the DER: SAN, key usage, EKU serverAuth, 397 days. ring signs.
- The key is `/etc/ssl/httpd.key` (0600), the certificate `/etc/ssl/httpd.pem`.
- `httpd` leaves `/bin/core` for its own binary, because TLS is about 750 KB (the maintainer's rule from up to 1 MB).

### Daemons
- `/sbin/svcd`, a root program started once by `login` at boot, runs the `[daemon name]` blocks of `/etc/services`. Each block gives a binary, args, user and restart policy. `init` skips these blocks.
- A daemon's output goes to `/var/log/<name>.log`. Restart backoff is the same as `init`'s: 0, 0.1, 0.4, 1.6, 3.2 s, and the 5th crash in a minute stops it.
- To learn which daemon ended without polling, `init::WAIT` takes `ANY_CHILD`. The reply is the PID of an ended child; a `WAIT` for that PID then gives its code.

## Consequences
- The filter is not stateful for TCP. A non-SYN probe (an ACK scan) reaches smoltcp and gets an RST, so the port shows "unfiltered" rather than "filtered". A SYN scan sees only the allowed ports.
- Rules cost nothing for established traffic: one header parse per frame. TCP with 50 rules is measured by `bench` (`net_fw_slowdown_pct`, budget 5 %).
- There are no inbound rules by user (packets carry none), and no NAT or forwarding.
- `svcd` itself is not supervised by `init`. If it dies, the next login screen (after a logout) starts it again.
