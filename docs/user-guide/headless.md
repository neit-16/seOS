# The headless build (edge devices)

The headless build is seOS without the screen and the desktop: a serial console, the network, `sshd` and the rest of the command line. It is meant for small devices on the network edge, managed over SSH. It needs about 7 MB of RAM once running.

## Build and run it

```sh
cargo xtask run --headless --fresh   # QEMU; the serial console is in this terminal
```

`--fresh` makes a new disk. The headless disk has no desktop programs (`/bin/desk` and its commands).

Log in on the console (`root`, then choose a new password), or from the Mac over SSH once you have a password or a key (`docs/user-guide/network.md`):

```sh
ssh -p 2222 root@127.0.0.1
```

The other commands take the same flag: `cargo xtask test --headless`, `cargo xtask vbox-test --headless`, `cargo xtask image --headless`.

## What is different

| | Normal build | Headless |
|---|---|---|
| Screen, desktop, USB keyboard and mouse | Yes | No: the serial console and SSH |
| Disk block cache | 2 MiB | 512 KiB |
| TCP connections at once | 52 | 20 |
| RAM idle, `sshd` running, one shell | about 20 MiB | about 7 MiB |

Everything else is the same: users and permissions, files, the network and firewall, HTTPS, `sshd`, `scp` and `sftp`.

## Random numbers

If the machine has a virtio-rng device (QEMU: `-device virtio-rng-pci`, which `cargo xtask run` adds), seOS mixes 64 bytes from it into its random pool at start. The boot log says `devices: virtio-rng: 64 bytes mixed into the random pool`. Without one, seOS uses the sources it always used: timing jitter, the clock and a seed kept on the disk.
