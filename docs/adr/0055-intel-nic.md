# ADR-55: Intel network cards in `nic`

**Status:** Proposed. start the Intel drivers (milestone 6).

## Context

- **Milestone 6:** drivers for real chips that QEMU emulates, so that the same driver serves real hardware with the chip. the Intel 82574L (`-device e1000e`) and the 82576 (`-device igb`) in `nic`; `net` unchanged (its card layer of earlier, ADR-35); the tests on virtio-net and on the Intel cards.
- **DMA is confined** (ADR-51): a driver maps its registers read-only and asks `dmaguard` for every write that can aim DMA; every structure the device reads addresses from is a control object the driver cannot write.
- **What QEMU's models do** (read in `hw/net/e1000e_core.c`, `igb_core.c`):
  - The 82574L DMAs through queue 0 only while `RCTL.EN` / `TCTL.EN` are set (`TARC0` enabled from reset). Queue 1 has a zero length and cannot be written. Receive buffers are `RCTL`'s size (BSIZE, BSEX, or FLXBUF when non-zero). Descriptors are legacy unless `RFCTL.EXSTEN` is set, and packet-split only with `RCTL.DTYP`.
  - Reading `ICR` clears it when MSI-X is off; the MAC is in `RAL0`/`RAH0` from reset.
  - The 82576 model handles advanced descriptors only (legacy ones are a TODO in QEMU) and has per-queue enables (`RXDCTL`/`TXDCTL`), buffer sizes and types (`SRRCTL`), and head write-back addresses (`TDWBAL`).

## Decision

### `drivers/e1000`: the 82574L
- One receive and one transmit queue of 64 legacy descriptors; INTx. Receive buffer `i` belongs to descriptor `i` for good (2048 bytes); frames of 1536 bytes at most are sent.
- The crate stays free of the system: a `Guard` trait (`write`, `object`, `sync`, `control`), as in `nvme` and `xhci`. `nic` implements it with `CAP_GUARD` calls.
- **DMA region** (232 KiB, a 256 KiB piece, as virtio's): the two rings' shadows (a page each), then the buffers.

### `dmaguard`: class `E1000`
- **Registers** (BAR 0, 32-bit writes):
  - free: `CTRL` (a reset also clears what `dmaguard` follows), `ICR`, `IMS`, `IMC`;
  - `RCTL`: only with 2048-byte buffers and legacy descriptors (DTYP, BSIZE, BSEX, FLXBUF all 0, `dmacheck::e1000::rctl`);
  - queue 0's base and length: only while the ring is off;
  - everything else refused: the other queues, `RFCTL`, `PSRCTL`, heads and tails.
- **Enabling a ring** (`RCTL.EN`, `TCTL.EN`): its base must start a control object of the ring's kind that holds its length (whole 128-byte blocks), with a shadow in the data zone. `dmaguard` then sets head and tail to 0, so the card holds no descriptor yet.
- **`SYNC`** (ring, new tail): the descriptors from the old tail to the new one are copied once from the shadow, checked, written into the real ring, then the tail register is written. Receive descriptor: 2048 bytes at its address inside the data zone. Transmit descriptor: legacy only (`DEXT` clear), its length at its address inside the data zone. Proven with Kani (`e1000_descriptors_stay_in_data`).
- The card reaches only descriptors `SYNC` showed: it works from head to tail, and only `dmaguard` moves the tail.
- **`DROP`**: `dmaguard` resets the card, so it holds no address of the old driver's rings when the next driver turns bus mastering back on.

### The rest
- `devices` lists the 82574L (8086:10d3) with the virtio-net cards; `sysinit` gives its `nic` the class from the function's vendor.
- `cargo xtask <test|...> --e1000e`: QEMU's card 0 is an 82574L (no option ROM).

## Consequences

- The same `net` and the same tests over another card; `nic` holds two drivers behind one `Dev` enum.
- One `SYNC` per batch each way, as virtio.
- The 82576 needs its own checks (advanced descriptors, `SRRCTL`, queue enables, `TDWBAL` refused):.
