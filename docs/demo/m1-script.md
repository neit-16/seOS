# M1 demo script: seOS in text mode

Milestone M1 (end of): steps 2, 4, 6, 7, 8 and 10 of the first release demo, on **VirtualBox 7.2 ARM** on an Apple Silicon Mac, through the VM's serial console. The same script runs automatically: `cargo xtask m1 --platform vbox` (and `cargo xtask m1` on QEMU), logs in `logs/<date>-m1/`.

## Before the demo

1. Build the VM once: `cargo xtask vbox-create`.
2. Start it: `cargo xtask run --platform vbox` (a fresh disk with the demo accounts), then connect a terminal to the console: `nc 127.0.0.1 6001` (the port `xtask` prints). The host needs Internet access for step 6.
3. Have the budget table ready: `cargo xtask budget` (see "Budgets" below).

Passwords: `alice` / `alice` at the first login, then the new one chosen (`alice-pw` below); `root` / `root` likewise. Each account must choose a new password at its first login.

## Script

Lines starting with `>` are typed; the rest is what appears (abridged).

### Step 2 — Log in; a wrong password is refused

```
seOS login: alice
Password: (typed: wrong)          > nothing is shown while typing
Login incorrect
seOS login: alice
Password: (typed: alice)
You must choose a new password.
New password: (alice-pw)
Retype new password: (alice-pw)
Password changed.
Welcome to seOS. Type 'help' for the list of commands.
/home/alice>
```

### Step 4 — Files, processes, pipes and redirection

```
> mkdir work; cd work
> echo hi > a.txt; cp a.txt b.txt; mv b.txt c.txt
> ls | grep txt
a.txt
c.txt
> cat a.txt
hi
> rm c.txt; ls
a.txt
> ps
   PID  STATE         MEM  NAME
     1  server     160 KiB  ui
   ...
> counter 100            (then Ctrl+C: the program ends, the shell stays)
counter: 1
^C
> kill 1                 (alice may not end a system service)
kill: no such process: 1
```

### Step 6 — The network through VirtualBox's NAT

```
> ifconfig
eth0: link up, MAC ...
  inet 10.0.2.15/24 (DHCP)
> ping -c 5 8.8.8.8
reply from 8.8.8.8: seq=1 time=... ms
...
5 sent, 5 received, 0% loss
> fetch http://example.com | grep title
    <title>Example Domain</title>
fetch: HTTP/1.1 200 OK (... bytes)
```

(The first echo through the NAT is sometimes lost: "no reply: seq=1". `https://` URLs answer "HTTPS is not supported yet".)

### Step 7 — A program that crashes, one that eats all its memory

```
> crash
[WARN  init::process] pid ... (crash): data access fault at 0x0, ...; killed
> hog
hog: out of memory after 15... KiB
> echo still alive
still alive
```

Only the program ends; every program has its own memory budget (16 MiB).

### Step 8 — Another user's file is refused

```
> cat /home/bob/notes.txt
cat: /home/bob/notes.txt: permission denied
> ls -l /home/bob
-rw------- bob      users ...  notes.txt
```

### Step 10 — Power off, start again: the file is still there

```
> echo "saved before power off" > keep.txt
> sudo shutdown            (powering off is for root; alice is in the admin group)
[sudo] password for alice: (alice-pw)
Powering off.
```

The VM goes to *Powered Off*. Start it again (`VBoxManage startvm seOS --type headless`, or the VirtualBox window), connect the console, then:

```
seOS login: alice
Password: (alice-pw)
> cat work/keep.txt
saved before power off
> sudo shutdown
```

## Budgets (M1)

| Measure | Budget | How to see it |
|---|---|---|
| RAM in use, idle at the login screen | ≤ 16 MB | `cargo xtask budget` (`ram_used_bytes`); in the demo, `free` |
| System size on the disk | ≤ 16 MB | `cargo xtask budget` (`system_disk_bytes`) |
| Boot, kernel start to the login screen | ≤ 1 s | `cargo xtask bench` (`boot_to_prompt_us`) |

## If something goes wrong

- No `seOS login:` within 10 s: the VM's serial console is not connected (`nc 127.0.0.1 6001`), or the disk was not built (`cargo xtask run --platform vbox`).
- `ping`/`fetch` fail: check the host's Internet access; `ping 10.0.2.2` (the NAT gateway) must answer.
- Everything else: the full log of the automated run is in `logs/`.
