# ADR-57: SD cards in `blk`, USB sticks through `usbdisk`

**Status:** Accepted.

## Context

- **Milestone 6:** drivers for real chips and standards that QEMU emulates. an SD card behind an SD host controller (`-device sdhci-pci` + `sd-card`) as the system disk, and USB mass storage (`-device usb-storage`) through the USB host of.
- **DMA is confined** (ADR-51): only `dmaguard` writes what can start or aim DMA.
- **What QEMU's SDHCI model does** (read in `hw/sd/sdhci.c`, `sd.c`, 11.1.1):
  - Three ways to DMA: SDMA from `SYSAD` (a write to its top byte may start a transfer at once), ADMA2 from the descriptor table at `ADMASYSADDR`, and the addresses in that table. `HOSTCTL` selects SDMA or ADMA; a reset of everything selects SDMA again.
  - ADMA2 descriptors: valid, end, interrupt, an action (transfer, or a link to another table anywhere), a length (0: 64 KiB) and an address. The table pointer stays after the last descriptor read: it must be set again before each transfer.
  - A transfer that ends (block count) before the descriptors do, or the other way round, is an ADMA length error.
  - Cards up to 2 GB are SDSC (byte addresses, CSD version 1), larger ones SDHC (block addresses). The image's size must be a power of two.
- **USB pipes** (ADR-49) moved data on bulk and interrupt endpoints only; mass storage's class requests (Get Max LUN, Bulk-Only reset) go on endpoint 0.

## Decision

### `drivers/sdhci` in `blk`
- `blk` drives an NVMe controller if there is one, else an SD host controller (PCI class 08 05). `sysinit` makes the same choice for the `dmaguard` window's class (`SDHCI`), from the functions' class codes.
- One card, 1-bit bus, 512-byte blocks; reads and writes of up to 64 KiB (CMD17/18, CMD24/25 with auto CMD12) through ADMA2 with 32-bit addresses. The controller does one command at a time: requests wait in a queue in the driver; `fs` sees the same `BlkPage` as with NVMe (ADR-48).
- The table's shadow is the region's first page (inside `nvme::RESERVED`, so `fs`'s cache does not move). Before each transfer: the entries (one per page), `SYNC`, the table pointer again, block size and count, argument, then the command.
- No volatile cache: `FLUSH` completes at once, as on an NVMe disk without one.

### `dmaguard`: class `SDHCI`
- **Refused:** `SYSAD`, the data port, `HOSTCTL`'s ADMA1 and 64-bit ADMA, `ADMASYSADDR` other than the table, and every register not below.
- **Free:** block size and count, argument, power, clock (16-bit), timeout, interrupt status and enables, `SWRST` (a reset of everything is followed: the DMA select is SDMA again).
- **Checked:** a command with the DMA bit (`TRNMOD`, written with the command) only while `HOSTCTL` selects ADMA2 (32-bit), `ADMASYSADDR` names the table, and the table has been synced.
- **The table** (one page, kind `ADMA_TABLE`): entries reach it only through `SYNC`, each copied once from the shadow, checked (`dmacheck::sdhci::entry`: a valid transfer descriptor, no link, its buffer inside the data zone, the end on the last only), then written whole. Every entry ever written was checked, and the highest one written ends a table, so the controller never reads past it. Kani proves the entry check (`sdhci_descriptors_stay_in_data`).
- **`DROP`:** the controller is reset.

### USB control requests and `usbdisk`
- `usb::CONTROL` (`abi::usb`): a class request to an interface (`bmRequestType` 0x21 or 0xa1) on endpoint 0, with up to a page of data. Standard requests stay `usb`'s: they could change the device's address or configuration under it. HID devices are refused, as for transfers.
- `usbdisk` (in `/bin/core`, root): lists the sticks (bulk-only transport, SCSI), copies a stick's blocks to a file, or a file onto a stick (READ(10), WRITE(10), SYNCHRONIZE CACHE). Failed commands get REQUEST SENSE and are tried again; a transport error resets the stick (Bulk-Only reset, both halts cleared).

## Rejected alternatives

- **SDMA:** one contiguous buffer per transfer and a boundary interrupt to move on; `fs`'s pages are not contiguous. A bounce buffer would cost a copy of every block.
- **PIO through the data port:** every 4 bytes a request to `dmaguard`.
- **Mounting a stick in `fs`, or FAT:** in this change.
- **Standard requests on pipes:** a class driver has no need for them, and they could undo `usb`'s setup of the device.

## Consequences

- `cargo xtask <command> --sd`: QEMU's disk is a 512 MiB SD card (SDSC) instead of NVMe; the suite runs on it, except the UEFI boot (VirtualBox's path, from NVMe). VirtualBox has no SD host controller.
- One command at a time: an SD card is slower than NVMe under several requests (measured in the report).
- On QEMU an SD card reads 6 MB/s and writes 2–3 MB/s, whatever the driver does: QEMU's card model moves one byte at a time and reads or writes the image one block at a time (`known-limits.md`).
- `usbdisk` reads and writes raw blocks only; a stick's files need a host.
