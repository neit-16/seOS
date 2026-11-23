# ADR-34: the headless build, scratch memory, and DMA regions below 2 MiB

**Status:** Accepted.

## Context
The edge direction wants a device build that runs in "a few MB": at most 12 MB idle with `sshd`, 8 MB as a stretch. the earlier build used 20 MiB once logged in:
- `ui` 11 MiB, mostly the 1920 x 1080 framebuffer;
- `login` 8.6 MiB: Argon2's memory, kept after the password check (`sshd` kept its 8 MiB too);
- `fs` 2.5 MiB and `net` 2.8 MiB, each with a 2 MiB DMA region (block cache; virtqueues and TCP buffers).

Constraints:
- The heap never gives memory back to `init`. `dlmalloc` only trims the top of its heap, and `init` grows the heap in 2 MiB large pages, so trimming would keep a partial large page per trim.
- `fs` reads its configuration (`/etc/fs`) through its block cache, so the cache's size cannot come from that file.
- One set of program binaries: `/sbin/net` and the built-in servers are the same in both builds.

## Decision

### A build feature, not a separate system
- `init` has a `headless` feature (`cargo xtask build|run|test|vbox-test|image --headless`).
- `init` then does not hand `ui` the device `ramfb` is set up through, so `ui` stays the serial console. It also does not signal `ui` to look for USB. `login` already starts the desktop only with a screen.
- The disk leaves out `/bin/desk` and its commands.
- Sizes come from `init` as arguments: `fs dma_kib=512` (a 488 KiB cache) and `net tcp_buffers=20` (20 TCP connections, a 1 MiB region). Normal builds pass nothing and keep 2 MiB each. *Now headless builds keep `net`'s 52 TCP buffers too (ADR-39's shares made 20 too few for a server).*

### Scratch memory (`init::SCRATCH`)
- A program asks `init` for N bytes at a fixed address (`abi::SCRATCH`, at most 16 MiB). Asking again replaces the previous memory and frees it; asking for 0 bytes frees it.
- Whole 2 MiB pieces are large pages: one CSlot each.
- `libos::Scratch` wraps it: one at a time, freed on drop.
- `accounts::argon` runs Argon2 in scratch memory, so `login`, `sudo`, `passwd` and `sshd` give the 8 MiB back after each check.
- This replaces the earlier static buffer in `sshd`: memory goes back to the pool instead of staying in the heap.

### DMA regions below 2 MiB
- `DMA_ALLOC` of more than 1 MiB is still one large page.
- 1 MiB or less is an untyped piece of the next power of two, retyped into small pages in order. That keeps it physically contiguous, as the framebuffer does (ADR). Only that much is charged.

### virtio-rng in `devices`
- When the machine has one (QEMU `-device virtio-rng-pci`; VirtualBox ARM has none), `devices` maps it at start, reads 64 bytes and mixes them into the pool. Jitter, the RTC and the disk's seed stay.
- It uses the virtio glue of `drivers/virtio-net` (`Hal`, `Transport`), which now accepts a small region: a 16 KiB queue area and as many bounce slots as fit.
- `devices` gets the `pci-device` and `dma` caps for it.

### TCP buffers under pressure (`net`)
Found by `vbox-test --headless`: sshd refused every connection after the test's 40 garbage connections. Traced in `net`, `devices` and the kernel (diagnosis code removed since; the report):
- VirtualBox's NAT held the 40 connections and the 3 retries that followed, then delivered them all within about 100 ms.
- Each garbage connection ended in CLOSING with 304 bytes unacknowledged, and the NAT never acknowledges after its host side closed. 18 such sockets used up the 20 buffers.
- The listener then had no socket, and `net` reset the retries that came in the same burst.

The fix:
- **Orphans make room.** A listener that needs a socket and finds no free buffer takes the oldest closing socket's buffer. Its program has closed it; it only waits for ACKs. A listener never has no socket while orphans hold buffers. Linux kills orphaned sockets under memory pressure in the same way.
- **Shorter wait after both FINs.** A socket in CLOSING or LAST-ACK waits at most 2 s for its ACKs, not the whole 10 s linger. An alarm wakes `net` at that time.
- **Closing sockets are reaped before each request and before the stack runs,** and listeners are topped up then. A connect after a quiet spell no longer finds no buffer while some could be freed, and a listening socket is replaced as soon as a buffer frees.
- `net` says `net: no free TCP buffer (…)`, with the states holding them, at most every 10 s.

## Consequences
- Measured (`budget`, QEMU, release build): the headless build idle with `sshd` and root's shell is 6.7 MiB (`ram_headless_bytes`); `sshd` listens 32 ms after the machine starts, self-tests left out (`sshd_ready_us`).
- `login` after a login: 380 KiB, was 8.6 MiB. This holds in normal builds too.
- A headless machine has 20 TCP buffers, not 52. A flood of connections fills them sooner, but listeners keep a socket while orphans hold buffers.
- An orphan freed early loses what its peer had not acknowledged yet. That happens only when no buffer is free.
- `devices` grew from 42 to 53 KB (the virtio-rng driver).
- The heap still never shrinks. Other long-lived programs that need a big buffer for a moment should use `Scratch`.
