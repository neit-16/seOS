# Draft: pull request to smoltcp

For the maintainer to post (an outward action), at https://github.com/smoltcp-rs/smoltcp. `fix.patch` is against 0.14.0, the version seOS uses. Before posting:
- rebase it on smoltcp's `main`;
- drop the `seOS:` comments;
- run `cargo test` and `./ci.sh` there.

---

**Title:** Rate-limit neighbor discovery per address, not per cache

`neighbor::Cache` keeps a single `silent_until`. Once `limit_rate` is called after an ARP request or Neighbor Solicitation for one address, every lookup of **any** address that is not cached returns `RateLimited` for `SILENT_TIME` (1 s). So the first packet to a second neighbor waits up to a second behind a request for an unrelated one.

**Seen on a QEMU guest** (user networking, capture on the guest's card):
- At boot, a DNS query to `10.0.2.3` triggers an ARP request for it.
- A ping to the gateway `10.0.2.2`, issued about 30 ms later, produces nothing on the wire for 1,018 ms. Then the ARP request for the gateway goes out, and the echo with it.
- The first ping took 0.6–0.9 s on every boot.
- A device talking to many LAN peers pays up to a second for each new one, one after the other.

**Change:**
- `silent_until` becomes a `LinearMap<IpAddress, Instant, IFACE_NEIGHBOR_CACHE_COUNT>`: one quiet time per address asked for.
- `limit_rate` takes the address and drops expired entries.
- `lookup` returns `RateLimited` for an address still quiet. When every slot holds an address still quiet, it returns `RateLimited` for all, as before, so the request rate stays bounded (at most `IFACE_NEIGHBOR_CACHE_COUNT` requests per `SILENT_TIME`).
- `SocketMeta`'s own per-socket wait (`DISCOVERY_SILENT_TIME`) is unchanged.

**Test:** `test_hush` also checks that a second address is `NotFound` while the first is rate limited.

**Checked on 0.14.0:**
- `cargo test --lib`: 674 pass.
- The capture again: the ARP request for the gateway goes out 11 ms after the one for the DNS server, and the first ping takes 0.064 ms.
