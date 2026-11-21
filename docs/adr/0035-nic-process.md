# ADR-35: the network card's driver as its own process (`nic`), buses and several cards

**Status:** Accepted.

## Context
Before this, `net` drove the virtio-net card itself: the driver, TCP/IP, the firewall, capture and loopback were one process. Goals for - `net` keeps only TCP/IP; a new card (Raspberry Pi 4's GENET later) is a new driver, not a change to `net`.
- The driver may crash without breaking connections.
- virtio-mmio (QEMU `virt`) as well as PCI; several cards.
- TCP at least 20 MB/s and at most 15 % slower than before (88 MB/s).

## Decision

### `nic`: one process per card
- `init` starts a `nic` per card (`nic0`... in `svc list`, `[nic]` in `services.conf`), at `net`'s priority (185, as `fs`, whose PCI line it may share: ADR-24).
- Arguments: `pci=<bdf>` or `mmio=<address>`.
- Between `nic` and `net`, for each card, a shared region of 65 pages owned by `init`:
  - a `NicPage` (generation, link, MAC);
  - a receive ring and a send ring, 64 slots of 2 KiB each.
- The rings use free-running u32 counters (slot = counter % 64) with Acquire/Release ordering.
- `init` owns the region, so it outlives a restart of either side. In `nic` it is at `abi::nic::REGION`; in `net`, card `i`'s region is at `PORTS + i * STRIDE`.
- Doorbells are notifications, minted by `init` in both directions (`connect_nic`):
  - `net` rings `nic` when it has frames to send;
  - `nic` signals `net` (bit `NOTIFY_FIRST << i`) when frames came in, when ring room frees after `tx_full`, and when the link changes.
- `net` keeps the firewall, `capture`, loopback and neighbour learning. It copies each frame once, between a ring slot and smoltcp's buffer.
- `devices` lists the virtio-net PCI functions in `DevPage::nics`.

### Priority: the same as `net`
- At one above `net` (the first version), `net`'s doorbell preempted it for each frame: `nic` sent that one frame and gave the CPU back, two switches a frame.
- QEMU did not show it (TCP 86 MB/s). VirtualBox did: SFTP downloads at 13 and 15 MB/s in two runs, against 19–25.
- At the same priority, the doorbell wakes `nic` without preempting `net`; `nic` runs when `net`'s pass ends and sends its frames together. VirtualBox downloads: 23 MB/s again (A/B measured, same code otherwise).

### Restarts
- A `nic` that ends (crash, `svc restart nic0`) is started again by `init`'s service policy.
- Before `init` frees its memory, the card stops writing DMA:
  - PCI: bus mastering off, as for every driver;
  - virtio-mmio: a reset (status 0), since it has no bus-master bit.
- The new `nic` resets the card, sets it up, bumps `generation` and signals `net`. Frames lost meanwhile are sent again by TCP.

### The bus layer
- `virtio_net::Bus` is either `Pci` (our VirtualBox-safe PCI transport) or `Mmio` (`virtio-drivers`' MMIO transport). The driver above is the same.
- virtio-mmio cards are found by `init` at boot:
  - QEMU `virt` describes 32 transports in the DTB, with or without a device behind them;
  - `init` reads each transport's magic and device ID (1 = network);
  - for a card, it keeps the registers' page and makes its IRQ handler while it still holds IRQControl.
- When it starts that card's `nic`, `init` maps the page at `abi::nic::MMIO` and gives the interrupt (a line of its own, not shared) in `CAP_IRQ`.
- PCI cards come first, then MMIO cards, at most 4 (`abi::nic::MAX`).

### Several cards in `net`: one stack, routing by source address
- `net` keeps one smoltcp interface: eth0's MAC address, and every card's IPv4 address with eth0's first.
- The device below it is a set of links:
  - **Out:** a frame leaves on the card that owns its source address (ARP: the sender's address). Its source MAC address is rewritten to that card's. smoltcp chooses the source address in the destination's network, so the route follows from the addresses.
  - **In:** frames are taken from each card in turn, and the destination MAC address is rewritten to the stack's.
- DHCP per card: smoltcp hands DHCP's answers only to the first DHCP socket of an interface. So eth1... each run DHCP on a small interface of their own (`nic::LinkDevice`), with the card's own MAC address. DHCP answers that come in on that card go there, and its frames go straight out on the card.
- The gateway, DNS, MTU and NTP come from eth0's DHCP; the other cards only get an address in their own network.
- `ip addr` and `ip link` show each card with its own addresses and counters.

### Rejected alternatives
- **An interface and socket set per card in `net`:** every socket, listener and TCP buffer would belong to one card, and every one of the 54 places that use the socket set would change. A listener would need a socket, and a TCP buffer, on each card.
- **One socket set polled by several interfaces:** smoltcp skips TCP sockets whose address the interface does not own. But DHCP, and UDP/ICMP sockets bound to no address, would go out on whichever interface ran first.

## Consequences
- Measured on QEMU:
  - TCP 86 MB/s (88), about 2 % slower;
  - SFTP 25 MB/s up and 21 MB/s down;
  - a 48 MiB download through a `nic0` restart arrives whole, at the same speed (the restart takes milliseconds).
- QEMU tests always run two cards: virtio-net-pci (eth0, 10.0.2.0/24) and virtio-net-device on virtio-mmio (eth1, 10.0.3.0/24, its SSH at the host's port 2223).
- IPv6 stays on eth0; eth1... drop IPv6 frames.
- `ifconfig` shows eth0 only; `ip addr` shows all cards.
- Link up and down are reported for eth0 only.
- eth1...'s DHCP renews by broadcast only (rebinding), since its small interface holds no address to answer ARP with. That is fine for leases of hours (a code `shortcut:`).
- `init` spends about 600 more CSlots at boot (`nic`'s objects, 65 region frames and their copies in `nic` and `net`).
- Found on the way: `net`'s TCP buffers on the heap cost `init` one CSlot per 4 KiB page, about 400. A fourth desktop window then could not get its surface (`OutOfSlots`, shown as `TooLarge`). The buffers now come from scratch memory: one 2 MiB large page, one CSlot. `OutOfSlots` is now reported as `NoMemory`.
