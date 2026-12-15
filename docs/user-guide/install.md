# Installing seOS on VirtualBox

You need a Mac with Apple Silicon (M1 or later) and Oracle VirtualBox 7.2 or later (free, from virtualbox.org). Nothing else is installed on the Mac.

1. Download `os-0.7.0.ova` from the release, or build it yourself with `SEOS_UPDATE_KEY=<your update key's public key> cargo xtask release` (`target/dist/os-0.7.0/`, see `updates.md`).
2. Open VirtualBox and choose **File → Import Appliance…**.
3. Choose the downloaded file and click **Next**. The window shows *seOS 0.7.0*. Keep every setting as it is and click **Finish**. Importing takes a second.
4. Select **seOS** in the list and click **Start**.
5. A few seconds later the login screen appears.

![Login screen](images/login.png)

Log in as `alice` with the password `alice`; you then choose a new password. The other accounts are `bob` / `bob` and `root` / `root` (`accounts.md`). The rest of this guide starts at `desktop.md`.

**To power off:** **○ Power → Shut down** on the taskbar, or `shutdown` in a Terminal. Your files stay on the VM's disk for the next start.

Prefer these to VirtualBox's **Power off** or closing the window. seOS writes a change to the disk within a second, so a power-off right after a change can lose it. The file system itself stays whole.

**To remove seOS:** right-click **seOS** in VirtualBox → **Remove… → Delete all files**.

## Upgrading from 0.6.0

0.6.0 has no `update` command, so it cannot update itself to 0.7.0. Install 0.7.0 as a new VM:

1. Copy the files you want to keep to the Mac over SSH, with 0.6.0 running: `scp -P 2222 alice@localhost:/home/alice/notes.txt .` (`network.md`).
2. Remove the 0.6.0 VM (above).
3. Import 0.7.0.

From 0.7.0 on, `update apply` installs later releases in place and keeps your files (`updates.md`).

## What the VM has

- **Processor and memory:** 1 CPU (seOS uses one core), and 1 GB of RAM, the least VirtualBox allows for ARM. seOS itself uses about 25 MB of it with the desktop.
- **Disk:** 256 MB. It grows as files are written; the OVA holds only what is used.
- **Network:** NAT. The Mac's ports reach seOS's, and listen on the Mac's `127.0.0.1` only:
  - 8080: its web server on port 80;
  - 8443: its HTTPS server;
  - 2222: its SSH server on port 22.
- **Input and screen:** a USB keyboard and tablet, and the screen at 1920 × 1080.
- Audio and the serial port are off.

## Running WebAssembly

`run app.wasm` runs a module on `wasmi`, the interpreter, as soon as it is copied in (`wasm.md`).

The faster engine, `/bin/aot`, runs only modules compiled and signed by a key listed in `/etc/aot-keys`, and the release image lists none. Until you add your key, `/bin/aot` runs nothing, and neither do:
- WASI 0.2 components;
- modules that need exceptions (Lua, C++).

`wasm.md` says how to compile, sign and add the key.

## Troubleshooting

| What you see | What to do |
|---|---|
| Import fails, or the VM does not start with a message about the platform or architecture | VirtualBox is older than 7.2. Install 7.2 or later. |
| VirtualBox says the machine's architecture is not supported | The Mac has an Intel processor. seOS runs on Apple Silicon (ARM64) only. |
| A black window, nothing after 30 seconds | Close the window and choose **Power off**, then start again. If it stays black, send a serial log (below). |
| The login screen is too large for the Mac's screen | **View → Scaled Mode** in the VM's window. The size inside seOS stays 1920 × 1080. |
| The mouse pointer is offset | **Input → Mouse Integration** must be on (the default). |
| `ping` or `fetch` gets no answer | The Mac must be online. For HTTPS certificate errors, see `network.md`. |
| `run` says `not signed by a key in /etc/aot-keys` | The module needs `/bin/aot`, which trusts no key yet: see "Running WebAssembly" above. |
| The VM hangs before the login screen after you changed **Serial Ports** | Set Port 1 back to off, or to **Raw File** (below). The *Disconnected* mode hangs VirtualBox's firmware. |

## Sending a serial log with a bug report

seOS prints its system log on the serial port, which is off in the OVA.

1. With the VM powered off: **Settings → Serial Ports → Port 1**, tick **Enable Serial Port**, **Port Mode: Raw File**, **Path/Address:** a file such as `~/seos-serial.log`. (Do not choose *Disconnected*.)
2. Start the VM and repeat what went wrong.
3. Power off, and attach the file to the bug report.

`logs` (as root) shows the same system log inside seOS.
