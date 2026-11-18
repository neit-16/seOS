# The screen

seOS shows its console on the VM's screen and on the serial port. Programs can also draw: `paint-demo` opens a drawing area (left button draws, right button clears, Ctrl+C ends it).

## Screen size

`/etc/ui` sets it. Only root may change the screen size (the screen is shared by everyone): edit the file with `sudo edit /etc/ui`; `login` applies it at the next login screen, so log out to see it.

```
width = 1920
height = 1080
```

At least 640 × 480. The default 1920 × 1080 takes an 8 MiB framebuffer, within `ui`'s 12 MiB memory. Larger sizes need more (width × height × 4 bytes, rounded up to a power of two): raise `memory` of `[ui]` in `/etc/services` first. If the new size does not fit, `login` prints why and the screen keeps its size.

The VirtualBox window does not resize the screen (that needs Guest Additions, not in the first release); scale the window instead (View → Scaled Mode).
