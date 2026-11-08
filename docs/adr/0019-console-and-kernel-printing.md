# ADR-19: `ui` owns the UART; kernel printing off

**Status:** Accepted.

## Context
The console needs input, so a user-level driver must own the PL011 and its interrupt. A debug seL4 kernel reserves the PL011 for its own printing; while it does, user space cannot map the UART or take its IRQ. QEMU virt and VirtualBox ARM each have a single PL011.

## Decision
- **`KernelPrinting=OFF`.** The PL011 and its SPI go to `ui` (`drivers/pl011`), the only process that prints. Every program's stdin/stdout/stderr are handles to `ui`; each `write` is printed at once, so lines from different programs never mix.
- **`init`'s output:** until `ui` runs, `init` drives the UART itself (it maps the frame from the DTB). Then it appends to a log ring in a page shared with `ui` and signals `ui`'s notification; `init` never calls `ui`, so the two can never deadlock. The page also carries the foreground process (input goes only to it).
- **Panics in `init`** always go straight to the UART (panic hook), so they are never lost; a mixed line is acceptable then. Faults of other processes are reported by `init` (it is their fault handler), replacing the kernel's fault printouts.
- **VirtualBox's PL011 inverts `UARTIMSC`** (a set bit masks) and never raises TX interrupts, so the inversion cannot be detected at run time. `kernel/vbox-arm.dts` marks the UART node with `os,imsc-inverted`; `init` passes it on to `ui`, which writes the mask accordingly. Its PL031 has the same inversion and ignores `RTCICR`.
- VirtualBox's UART 1 is a TCP server (`127.0.0.1:6001`) so that `vbox-test` can type into the console like the QEMU test does.

## Rejected alternatives
- Kernel printing on, `ui` printing through `seL4_DebugPutChar`: no input.
- A second UART for the console: neither target has one.
- `init` calling `ui` to print: `ui` could then never call `init`, and a slow `ui` would block `init`.

## Consequences
- Kernel `userError` messages and kernel fault printouts are gone; `init` reports faults itself.
- If `ui` dies, output stops until it is restarted (earlier service manager); `init`'s panics still reach the UART.
- `init` keeps a mapping of the UART for panics.

## Effect on simplicity, resources and speed
The kernel image shrinks (414 KB boot image, -5.7%). One output path for everything. The serial output no longer drops characters on VirtualBox (the driver waits for FIFO space).
