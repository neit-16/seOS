# System services and the system log

seOS runs these system services: `ui` (the console), `devices` (time, power, randomness, PCI), `blk` (the disk's driver), `usb` (the USB controller: keyboards, pointers, USB pipes), `fs` (files), `net` (the network card and TCP/IP, started from `/sbin/net` once the disk is mounted), `login` (the login screen) and `svcmgr` (the service manager). `init` starts them in that order. When one ends, `svcmgr` decides whether and when it starts again (ADR-46), and `init` starts it. After `net` starts again, programs' open connections report `connection closed`.

`svcmgr` is supervised by `init`: if it ends, `init` starts it again a second later, and the new one takes over the services and the daemons, which keep running meanwhile.

## If a service crashes

It starts again at once. If it crashes again, the next start waits 100 ms, then 400 ms, then 1.6 s. The 5th crash within one minute stops it for good (until the next boot), and `svcmgr` says so on the console. `devices` is the exception: it is the clock the waits are measured with, so `init` starts it again at once. So are the drivers with an interrupt, `blk`, `nic` and `usb`, unless they ended because their device is missing (exit code 1). Programs that were waiting for the service get an error (`Closed`) instead of hanging; their open files and console keep working with the new instance. Leaving a session (`exit`) is not a crash: the login screen comes back at once.

## `svc`

| Command | Does |
|---|---|
| `svc list` | Each service: state (`running`, `restarting`, `stopped`), process id, how many times it was restarted, memory budget |
| `svc restart <name>` | Root only: stop the service and start it again. For `fs`, cached data is written to the disk first |

```
/root> svc list
SERVICE    STATE         PID RESTARTS     MEMORY
ui         running         1        0   2048 KiB
devices    running         2        0   2048 KiB
blk        running         3        0   1024 KiB
usb        running         4        0   2048 KiB
fs         running        12        0   6144 KiB
login      running        40        0  16384 KiB
nic0       running         5        0   2048 KiB
```

`nic0`, `nic1`... drive the network cards, one each; `net` keeps TCP/IP. `svc restart nic0` (or a crash) starts the card's driver again: open connections and SSH sessions carry on, and TCP sends again what was lost. A `[nic]` block in `/etc/services` sets them all.

`blk` drives the disk; `fs` keeps the files and their cache. `svc restart blk` (or a crash) starts the disk's driver again: reads and writes in progress are sent to the disk again, and programs see only a short wait.

`usb` drives the USB controller: the keyboards and pointers, whose input it hands to `ui`, and USB pipes for root's programs (`docs/ipc/usb.md`). `svc restart usb` (or a crash) starts it again: it finds the devices again within 2 s, keys and the pointer come back, and pipe transfers in progress end with `Closed`.

## `/etc/services`

The services and their settings are built into the system (they start before there is a file system). A file `/etc/services` can change three settings per service, read when the disk is mounted:

```
[fs]
restart = always     # always | never
memory = 8192        # budget in KiB, 512 to 65536
cpu = 3000/10000     # at most 3 ms of CPU every 10 ms (µs); earlier
```

Any other key, an unknown service or a bad value makes the whole file ignored, with a line in the log. A memory or CPU change applies when the service next starts.

`cpu` (`ui`, `devices`, `fs`, `net`, `nic`) caps a service's CPU time: at most `budget` µs every `period` µs (500 µs ≤ budget ≤ period ≤ 1 s), even when the CPU is otherwise idle, so a service that loops cannot take the CPU from the services below it. Without it (the default), a service has no limit, as before. Since ADR-50 `ui`, `fs`, `net` and `usb` are passive: a request runs on its caller's time (counted in the caller's budget), so their `cpu` caps only the work their interrupts, doorbells and timers wake them for.

## Daemons

Programs that run in the background from boot, like the HTTPS server, are *daemons*. `svcmgr` (started by `init` once the disk is mounted, as root; ADR-46) runs the `[daemon name]` blocks of `/etc/services`:

```
[daemon httpd]
binary = /bin/httpd
args = --tls 8443
user = root          # a user from /etc/names
restart = always     # always | never
```

Two daemons are configured: `httpd --tls` (port 8443) and `sshd` (port 22). A daemon's output goes to `/var/log/<name>.log`. When it ends, `svcmgr` starts it again with the same delays as for a service (at once, 100 ms, 400 ms, 1.6 s, 3.2 s). The 5th end within a minute stops it, and `svcmgr` prints why on the console. `svc list` shows each daemon as `daemon` with its process (or `stopped`). `kill httpd` ends it, and `svcmgr` starts it again. Changes to `/etc/services` apply at the next boot.

Daemons are ordinary programs: their memory counts as a program's, not a service's.

## The system log

`logs` prints `/var/log/system.log` (and the previous file, `system.log.1`, before it). Root and members of the `admin` group can read it. It holds `init`'s messages (service starts and crashes, programs killed after a fault), logins, failed logins and `sudo` use, each line starting with the time since boot:

```
[     8.913] INFO init::process: svc: restarting fs (asked by pid 1125)
[     9.402] NOTICE login: failed for "nobody"
```

Records wait in a 64 KiB memory buffer and are written to the file in batches. At 1 MB the file is renamed `system.log.1` (the older one is dropped), so the log never takes more than about 2 MB.
