# The `usb` protocol

`usb` (ADR-49) drives the xHCI controller and the HID keyboards and pointers on it. Until earlier this was part of `ui` (ADR-25). Constants and layouts are in `abi::usb`, `abi::HidPage` and `abi::HidEvent`; `ui`'s side is `servers/ui/src/usb.rs`.

## Input for `ui`

`usb` has no IPC clients for input. It hands `ui` typed bytes and pointer reports through a page both map and a doorbell.

| What | Where | Owner |
|---|---|---|
| `HidPage`: a ring of `HidEvent`s | `abi::usb::PAGE_AT` in both | `init`, made once |

| Field | Written by | Meaning |
|---|---|---|
| `head` | `usb` | Events written; event `n` is in slot `n % EVENTS` (64) |
| `tail` | `ui` | Events read |
| `dropped` | `usb` | Events lost while the ring was full (`ui` 64 behind) |
| `events[i].at_us` | `usb` | When the controller's interrupt came, in µs of the counter every process reads. Input latency is measured from it |
| `events[i].kind` | `usb` | `KEYS` (1) or `POINTER` (2) |
| `KEYS`: `len`, `data` | `usb` | The low `len` (≤ 8) bytes of `data`, little-endian, are typed bytes |
| `POINTER`: `data`, `len`, `max` | `usb` | `data` = x << 32 \| y; `len` = buttons \| wheel << 8 (`i8`); `max` = the device's x << 32 \| y range |

1. `usb` fills the slot at `head`, then stores `head + 1` (Release), and signals `ui` (`CAP_UI`, `NOTIFY_USB`) once per interrupt or timer tick.
2. `ui` reads from `tail` up to `head` (Acquire), then stores the new `tail` (Release).

Key repeat is `usb`'s, on its own alarm from `devices` (`devices::ALARM` with `len` = 3, `CAP_USB_ALARM`).

## USB pipes

Class drivers in other processes move data on the bulk and interrupt endpoints of USB devices `usb` does not use itself (anything but the HID keyboards and pointers). The first user will be USB mass storage; the test is `usbtest` (in `bench`), which sends SCSI INQUIRY to QEMU's `usb-storage`.

**Who:** root's programs only (and `init`'s services, which run as root). A program asks `init` for a handle (`init::USB_CONNECT`): `init` refuses any other uid, then puts a handle to `usb` at `CAP_USB` and maps a session of `SHM_USB_SIZE` (64 KiB) at `SHM_USB` in the program and in `usb`. `usb` checks the uid in the badge again on every request.

| `control` code | `offset` | `len` | Reply |
|---|---|---|---|
| `usb::LIST` (1) | 0 | 0 | How many `DEVICE_LEN` (32-byte) records `usb` wrote into the session |
| `usb::TRANSFER` (2) | slot \| endpoint << 8 (bit 7: IN) \| timeout in ms << 16 (0: none) | bytes, at most `TRANSFER_MAX` (64 KiB; 4 KiB on an interrupt endpoint) | The bytes moved, once the transfer ended |
| `usb::CLEAR_HALT` (3) | slot \| endpoint << 8 | 0 | 0, once the halt is cleared at both ends |
| `usb::CONTROL` (4) | slot | data bytes (at most 4096) | the data stage's bytes. The session holds the 8-byte setup packet, then the data (sent, or received in its place). Class requests to an interface only (`bmRequestType` 0x21, 0xa1: Get Max LUN, Bulk-Only reset); not on HID devices |

A `LIST` record: slot, port, class, subclass, protocol, endpoint count (at most 4), two zero bytes, vendor and product (u16 LE), four zero bytes; then per endpoint its address, attributes (2 bulk, 3 interrupt) and max packet size (u16 LE). HID devices are listed (class 3) but refused.

`TRANSFER` sends the session's first `len` bytes (OUT) or receives up to `len` bytes into it (IN). The caller waits until the transfer ends, or until its timeout: then `usb` cancels the transfer on the controller (Stop Endpoint, then Set TR Dequeue Pointer past it) and the endpoint takes the next one. Without a timeout, a device that sends nothing keeps the caller waiting. Errors:

| Status | When |
|---|---|
| `NotPermitted` | Not root; or a HID device |
| `NotFound` | No such device or endpoint |
| `TooLarge` | `len` over 64 KiB |
| `WouldBlock` | A transfer is already in flight on that endpoint; or `len` over the endpoint's buffer (4 KiB on an interrupt endpoint) |
| `TimedOut` | The timeout passed; the transfer was cancelled |
| `Stalled` | The device stalled the endpoint: it refuses transfers until `CLEAR_HALT` (Reset Endpoint, Set TR Dequeue Pointer, CLEAR_FEATURE(ENDPOINT_HALT) to the device) |
| `Refused` | Another USB error (the class driver decides what next) |
| `Closed` | The device was unplugged, or `usb` ended (its pending callers all get it) |

`libos::usb` wraps it: `connect`, `list`, `send` and `receive` (each with an optional timeout), `clear_halt`.

The driver configures the first interface (alternate setting 0) that is neither HID nor a hub: its bulk and interrupt endpoints, up to four, each with a transfer ring and a buffer in `usb`'s DMA region: 64 KiB for a bulk endpoint, physically contiguous inside one aligned 64 KiB block so one TRB covers a whole transfer; a page for an interrupt endpoint. `usb` copies between that buffer and the session.

## Restarts

- **`usb`:** `init` turns off the controller's bus mastering and INTx before freeing it, and starts `usb` again at once (an exit code of 1, no controller, is left to `svcmgr`). The new `usb` resets the controller and enumerates the devices again; the ring and its positions are kept.
- **`ui`:** the new `ui` maps the same page and goes on from `tail`; `init` gives `usb` a send cap to the new `ui`'s notification.
- **`devices`:** `init` gives the new `devices` its send cap for `usb`'s alarm.
- **USB pipes:** a new `usb` gets every connected program's session mapped again and the programs a new handle; their pending transfers ended with `Closed`, and they send them again. When a connected program ends, `init` marks it in `HidPage::ended` and signals `usb` (`NOTIFY_CLIENTS`): its pending transfers are dropped, nothing is written into its session.
