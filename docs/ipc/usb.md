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

## Restarts

- **`usb`:** `init` turns off the controller's bus mastering and INTx before freeing it, and starts `usb` again at once (an exit code of 1, no controller, is left to `svcmgr`). The new `usb` resets the controller and enumerates the devices again; the ring and its positions are kept.
- **`ui`:** the new `ui` maps the same page and goes on from `tail`; `init` gives `usb` a send cap to the new `ui`'s notification.
- **`devices`:** `init` gives the new `devices` its send cap for `usb`'s alarm.
