# ADR-27: The OVA's VM: no serial port, no boot menu wait, NAT on localhost

**Status:** Verified.

## Context
it asks for an OVA whose serial port is off, that starts with no setting changed, and whose port 8080 reaches seOS's web server. Three facts of VirtualBox 7.2 ARM, found while building it:

1. With serial port 1 off, the machine has **no PL011** at all, and VirtualBox moves the devices after it down one place: the PL031 RTC to the PL011's address and interrupt (0xffdde000, SPI 0), the PL061 GPIO to the RTC's (0xffddd000, SPI 1), and the PCIe INTx lines one lower. The kernel's device tree (ADR-16) describes the machine with the port on.
2. The other serial modes do not help: *Disconnected* hangs VirtualBox's own UEFI firmware before it loads anything; *Raw File* is removed by the import; *TCP server* listens on every interface of the Mac, and "127.0.0.1:6011" is read as port 127; *Host Pipe* in server mode also hung the firmware.
3. The firmware waits 5 seconds in its boot menu (`Timeout`), half the start budget.

## Decision
- The OVA's VM has serial port 1 off. `init` maps the PL011's frame at start and checks its PrimeCell ID registers (`Pl011::probe`). If they are not a PL011's but a PL031's (PeriphID0 0x31), `init` sets `NO_UART`: `dtb::device` then returns the PL011's node for the RTC and the PL031's node for the GPIO, and `dtb::pcie` takes one off the INTx interrupt. `ui` runs without a serial console (`no-uart`), on the screen only.
- The elfloader's PL011 output gives up after 200,000 polls of a busy UART (`kernel/patches-tools/0001-elfloader-pl011-stuck-uart.patch`), and so does `drivers/pl011`.
- The OVA carries its UEFI variable store (`support/vbox/seOS.nvram.gz`) with `Timeout` set to 0. The OVF lists it first, before the disk, as VirtualBox's own export does.
- The NAT port forward binds the Mac's 127.0.0.1:8080 only.
- The user guide tells users who want a log to choose *Raw File* in Settings, never *Disconnected*.

## Rejected alternatives
- A second device tree for "no serial port" chosen at build time: two OVA variants, and a user who turns the port on breaks the boot. Probing works both ways.
- Shipping the port on in *TCP server* mode: it opens a port to the whole network.
- Leaving the 5 s boot menu: start to login would be 6.6 s, over the 5 s budget.

## Consequences
- The probe depends on VirtualBox's layout; a VirtualBox version that moves devices differently needs a new DTS dump (ADR-16) and a check of this rule. `vbox-test <ova>` runs with the port off and catches it.
- Without the port there is no early log; `logs` (as root) shows the system log once the system is up.

## Effect on simplicity, resources and speed
About 60 lines in `init` and `drivers/pl011`. Start to login on the OVA: 1.6 s (budget 5 s).
