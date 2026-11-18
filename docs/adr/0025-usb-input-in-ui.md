# ADR-25: USB keyboard and pointer in `ui`

**Status:** Accepted.

## Context
VirtualBox's ARM machine has no PS/2: keyboard and mouse are USB HID devices on an xHCI controller. ADR-3 puts the xHCI and HID drivers inside `ui`. The plan limits them: devices on root ports only, control and interrupt-in endpoints, no polling, at most 2,500 lines.

Two constraints come from the system. `ui` starts before `devices`, so it cannot ask for the PCI list at start. And `devices` prints through `ui`: if `ui` calls `devices` while `devices` calls `ui`, both wait for ever.

## Decision
- **`drivers/xhci`** (810 lines) and **`drivers/usb-hid`** (320 lines, with host tests) are crates linked into `ui`.
  - The xHCI driver resets the controller and sets up the device context array, the command ring and one event ring in a 2 MiB DMA region. For each device on a root port it runs Enable Slot and Address Device, reads the device, configuration and report descriptors, sets the configuration and the boot protocol (keyboards), then configures the interrupt-in endpoint. Reports and port changes come through the event ring and the controller's interrupt.
  - Commands and control transfers are synchronous: `ui` waits on its notification for the controller's interrupt or a 50 ms alarm, and keeps the other signals that arrive meanwhile for afterwards. This is like `fs`'s `wait_disk`; enumeration happens once per device.
- **Start-up handshake:** `devices` calls `init` (`DEVICES_READY`) once it has printed what it prints at start. `init` then gives `ui` a handle to `devices` and `devices` a send cap for `ui`'s alarm, and signals `ui` (`NOTIFY_USB_START`). From then on `devices` prints nothing, so `ui` may call it (PCI list, sleeps, alarms). On a restart of either, `init` does it again.
- **`ui` keeps the UART's IRQ handler in `CAP_IRQ`;** its PCI line (`PCI_IRQ`) goes to `CAP_USB_IRQ` with `NOTIFY_USB`. `ui`'s memory budget grows from 2 MiB to 4.5 MiB (the DMA region).
- **Keyboard bytes join the serial input** (`Ui::input`), so the shell, the editor and every program need nothing new. The boot protocol needs no report descriptor parser. Pointers (tablets and mice) get a minimal parser: buttons, X, Y and wheel of the report that has X. Events are queued for `ui::MOUSE`.
- **Key repeat uses `devices::ALARM`** (`len` = 2). `devices` now keeps one alarm entry per client, at its earliest deadline: clients ask again after every wake-up. Before, frequent alarms (from `net`'s TCP timers) could fill the table, and the key-repeat alarm was refused.

## What VirtualBox needed (QEMU accepted everything)
- **Reset recovery:** 10 ms after a port reset and 2 ms after SET_ADDRESS, as USB 2.0 asks. Without them, the keyboard's first GET_DESCRIPTOR timed out.
- **One device at address 0 per root hub, and slot IDs used as addresses.** The firmware leaves devices addressed, and VirtualBox keeps only the most recently reset device at address 0. A device keeping the firmware's address N then answers in place of the device `ui` gives slot N. Enumerating from the highest port down, resetting each port just before addressing it, gives every device its own address on both targets.
- **The keyboard stalls SET_PROTOCOL** (it only speaks the boot format). The stall is ignored; SET_IDLE is then skipped, because endpoint 0 is halted.
- **An interrupt-in transfer that fails is not queued again.** A halted endpoint would otherwise interrupt without end.

## Rejected alternatives
- **A separate USB process:** ADR-3 keeps input in `ui`, next to its only consumer, and saves an IPC hop per event.
- **The `xhci` register crate:** our register access is short. One more dependency would not shorten the code that matters (rings, contexts, enumeration).
- **An asynchronous enumeration state machine:** it is more code for something that happens once per device. The synchronous waits keep the other signals for later.
- **Starting USB from `ui`'s own start:** `devices`, with the PCI list, is not running yet.

## Consequences
- While a device is being enumerated (about 20-50 ms), console output and input wait.
- No hubs, no USB storage or audio; US layout only; the keyboard LEDs are not driven.
- Pointer coordinates use a fixed screen size.

## Effect on simplicity, resources and speed
1,350 lines in all (budget 2,500), no new dependency, `ui` +2.5 MiB (DMA). Interrupt to event in the program's hands: 20-100 µs (budget 2 ms).
