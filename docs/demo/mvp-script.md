# MVP demo script: seOS 0.1.0

The ten steps of the first release demo, from the release file to the second start. They run on **VirtualBox 7.2 or later** on an Apple Silicon Mac, as a new user would run them, with only `docs/user-guide/` to help.

The same script runs automatically on the release OVA: `cargo xtask vbox-test target/dist/os-0.1.0/os-0.1.0.ova` (logs in `logs/<date>-vbox-test/`). It imports the OVA, measures the time to the login screen, presses the power button, then turns the serial port on (TCP, localhost only) for the remaining steps, typing through the VM's USB keyboard and clicking through its tablet. On QEMU, `cargo xtask test` runs the same steps on every change.

## Before the demo

- A Mac with Apple Silicon, VirtualBox 7.2+ installed, online (step 6).
- `os-0.1.0.ova` downloaded, and its checksum checked: `shasum -a 256 -c SHA256SUMS`.
- No VM named *seOS* in VirtualBox (remove an old one with **Delete all files**).

Passwords: each account chooses a new one at its first login. Below, `alice` becomes `alice-pw`.

## Step 1 — Import and start

1. **File → Import Appliance…**, choose `os-0.1.0.ova`, **Next**. Expected: the appliance is *seOS*, version *0.1.0*, with a one-line description; no warning.
2. Keep every setting, **Finish**. Expected: done in about a second.
3. Select **seOS**, **Start**.

Expected: the login screen (honeycomb wallpaper, the "seOS" panel) within 5 seconds of Start. Measured: 1.6 s. From the file to the login screen: under 2 minutes, with 3 actions (Import, Finish, Start) and no settings changed.

## Step 2 — Log in; a wrong password is refused

Type `alice`, Enter, then a wrong password, Enter.
Expected: "Login incorrect", and the name is asked again.

Type `alice`, Enter, `alice`, Enter. Expected: "You must choose a new password". Type `alice-pw` twice.
Expected: the desktop.

## Step 3 — The desktop

Expected: a taskbar at the bottom with **▦ Applications** (the application menu), the user's name, the clock (UTC) and **○ Power**.

## Step 4 — Terminal

**▦ Applications → Terminal**. Type:

```
mkdir work; cd work; echo hi > a.txt; cp a.txt b.txt; mv b.txt c.txt; ls; rm c.txt; ls
ls | grep txt
cat a.txt
ps
kill 99999
```

Expected: `a.txt c.txt`, then `a.txt`; `a.txt`; `hi`; the process list (with `session`, `shell`, `ps`); `kill: no such process: 99999`.

## Step 5 — Text Editor and File Manager

**▦ Applications → Text Editor**. Type `xin chao seOS`, press **Ctrl+S**, type the name `ghichu.txt`, Enter.
Expected: the dialog closes; the file is saved in `/home/alice`.

**▦ Applications → File Manager**.
Expected: `/home/alice` lists `ghichu.txt` and `work/`. A double click on `ghichu.txt` opens it in the editor.

## Step 6 — The network

In the Terminal:

```
ping -c 3 8.8.8.8
fetch http://example.com | grep title
```

Expected: three replies with their times, then `3 received`; `fetch: HTTP/1.1 200 OK (… bytes)` and the page's title.

(The automatic test pings the NAT gateway `10.0.2.2` and fetches from a web server `xtask` runs on the host, so it does not depend on the Internet.)

## Step 7 — A crash and a memory hog end alone

```
crash
hog 15
echo still running
```

Expected: `pid … (crash): data access fault at 0x0 …; killed`; `hog: out of memory after … KiB` (it reached its memory limit); `still running`. The desktop and every other window keep working.

## Step 8 — bob's file

```
cat /home/bob/notes.txt
```

Expected: `cat: /home/bob/notes.txt: permission denied`.

## Step 9 — System Info, and responsiveness

**▦ Applications → System Info**.
Expected: "RAM: … MB used" about 32 MB (budget: 64 MB), and the process list, refreshed every second. `free` in the Terminal says the same.

Drag System Info around by its title bar, type in the Terminal, open and close applications.
Expected: no delay you can notice. Measured: a window move redraws in at most 3 ms, a key reaches the screen in under 1 ms, an application opens in about 11 ms.

## Step 10 — Power off, start again, the files are still there

**○ Power → Shut down**. Expected: the VM is *Powered Off* in VirtualBox (within a second).

**Start** again, log in as `alice` with `alice-pw`, open a Terminal:

```
cat ghichu.txt work/a.txt
```

Expected: `xin chao seOS` and `hi`.

## If a step fails

Note the step and what the screen shows, then follow "Sending a serial log" in `docs/user-guide/install.md`.
