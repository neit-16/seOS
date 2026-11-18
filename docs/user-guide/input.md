# Keyboard and mouse

seOS reads the keyboard from two places at once: the serial console (a terminal on the host) and a USB keyboard. In VirtualBox, typing in the VM's window uses the USB keyboard; nothing needs to be set up.

The USB keyboard has the US layout:
- Shift, Caps Lock, Ctrl (Ctrl+C stops a program, as on the serial console) and Alt;
- the arrows, Home, End, Page Up/Down, Insert, Delete, F1-F12.

A key held down repeats after half a second, 30 times a second.

The mouse is a USB **tablet**: the pointer follows the Mac's mouse in the VM's window without "capturing" it (in VirtualBox, *Settings → System → Pointing Device: USB Tablet*, which `cargo xtask vbox-create` sets). Until the graphical screen arrives, programs read pointer events themselves. Try `input-demo`: it prints the position and buttons as you move, click and scroll, until Ctrl+C (or `input-demo N`: N events).

The VM's USB devices can be removed and added again (QEMU's `device_del`/`device_add`); seOS notices and sets them up again. USB hubs, USB disks and other layouts are not supported in this version.
