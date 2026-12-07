# The `blk` protocol

`blk` (ADR-48) drives the disk's controller for `fs`: NVMe, or (ADR-57) an SD card behind an SD host controller when there is no NVMe controller. It has no IPC clients: `fs` talks to it through memory both map and a doorbell each way. Constants and layouts are in `abi::blk` and `abi::BlkPage`; `fs`'s side is `servers/fs/src/disk.rs`.

## Memory

Both belong to `init` and are made once, so either process can start again without losing the other's data.

| What | Where | Size |
|---|---|---|
| `BlkPage`: the disk's description and the requests | `abi::blk::PAGE_AT` in both | one page |
| The disk region (DMA, physically contiguous) | `abi::DMA` in both | 2 MiB (headless 512 KiB), `BlkPage::dma_len` |

The region starts with the driver's queues (`nvme::RESERVED`, 24 KiB); `fs`'s block cache follows, and the disk reads and writes it directly.

## `BlkPage`

| Field | Written by | Meaning |
|---|---|---|
| `dma_pa`, `dma_len` | `init` | The region's physical address and size |
| `block_size`, `blocks`, `model` | `blk` | The disk, written before `generation` |
| `generation` | `blk` | Bumped each time the controller is ready; 0: never yet |
| `reqs[i]` | `fs` | Request `i`: `op` (`READ` 0, `WRITE` 1), `len` bytes (whole blocks, at most 64 KiB), disk block `lba`, `pages` (region pages, each 4 KiB, one per 4 KiB of `len`) |
| `reqs[i].status` | `blk` | 0, an NVMe status, an SD error (0x10000 \| the error interrupt bits), or `u32::MAX` (refused: bad pages or bounds) |
| `submitted` | `fs` | Bit `i`: request `i` is filled in |
| `done` | `blk` | Bit `i`: request `i` finished (`status` set) |
| `crash` | `fs` | Test builds (`fs::BLK_CRASH`): `blk` panics once its next commands are in flight |

31 requests (the NVMe queue's 32 entries hold 31 commands).

## A request's life

1. `fs` fills `reqs[i]`, sets bit `i` of `submitted` (Release) and rings `blk` (`CAP_PEER`, `NOTIFY_REQ`).
2. `blk` gives the controller every request in `submitted & !done` it has not taken, checking that every page lies inside the region past the queues.
3. On the interrupt, `blk` sets `status`, then bit `i` of `done` (Release), and signals `fs` (`NOTIFY_DONE`).
4. `fs` reads `status`, clears bit `i` of `submitted`, then of `done`. That order means `blk` never sees the request submitted and not done until `fs` fills it again.

## Restarts

- **`blk`:** `init` turns the controller's bus mastering off before freeing it. The new `blk` resets the controller, bumps `generation`, sends every request in `submitted & !done` again, and signals `fs`. A read or a write done twice moves the same data, so `fs` and its callers see only a delay.
- **`fs`:** the new `fs` waits until no request is `submitted & !done` (the disk may still write into the region), clears both masks, and waits for `generation` to be non-zero.
