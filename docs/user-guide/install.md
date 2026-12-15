# Installing seOS

You need a Mac with Apple silicon (M1 or later) and VirtualBox 7.2 or later (free, from virtualbox.org).

## Install

1. Download `os-0.7.0.ova` from the release.
2. In VirtualBox, choose **File → Import Appliance…**, pick the file, and click **Finish**. Keep the settings as they are.
3. Select **seOS** and click **Start**. The login screen appears after a few seconds.
4. Log in as `alice`, password `alice`. You then choose a new password.

![Login screen](images/login.png)

Other accounts: `bob` / `bob` and `root` / `root` ([accounts](accounts.md)). Next: [the desktop](desktop.md).

## Turn it off

Use **○ Power → Shut down** on the taskbar, or type `shutdown` in a Terminal.

Avoid VirtualBox's **Power off**: changes from the last second may be lost.

## Remove it

Right-click **seOS** in VirtualBox, then **Remove… → Delete all files**.

## Coming from 0.6.0

0.6.0 cannot update itself. Install 0.7.0 as a new VM:
1. Copy your files to the Mac, with 0.6.0 running: `scp -P 2222 alice@localhost:/home/alice/notes.txt .`
2. Remove the old VM.
3. Install 0.7.0.

Later versions install with `update apply` and keep your files ([updates](updates.md)).

## What the VM has

- 1 CPU and 1 GB of RAM. seOS itself uses about 25 MB.
- A 256 MB disk.
- Network through NAT. From the Mac, and from the Mac only:
  - `ssh -p 2222 alice@localhost`: SSH;
  - http://localhost:8080: the web server;
  - https://localhost:8443: the HTTPS server.

## Fast WebAssembly

`run app.wasm` works right away, on the interpreter.

The fast engine, `/bin/aot`, only runs modules signed with a key you trust. The image trusts no key, so add yours first ([how](wasm.md)).

## Problems

| You see | Do this |
|---|---|
| Import fails, or a message about the platform or architecture | Install VirtualBox 7.2 or later. On an Intel Mac, seOS cannot run. |
| A black window for 30 seconds | Choose **Power off**, then start again. Still black? Send a serial log (below). |
| The screen is too big | **View → Scaled Mode**. |
| The mouse pointer is off | Turn on **Input → Mouse Integration**. |
| `ping` or `fetch` gets no answer | Check that the Mac is online. |
| `not signed by a key in /etc/aot-keys` | Add your key: see "Fast WebAssembly" above. |
| The VM hangs after you changed **Serial Ports** | Set Port 1 back to off, or to **Raw File**. Never use *Disconnected*. |

## Send a serial log with a bug report

1. With the VM off: **Settings → Serial Ports → Port 1**. Tick **Enable Serial Port**, choose **Raw File**, and type a path such as `~/seos-serial.log`.
2. Start the VM and repeat the problem.
3. Turn the VM off and attach the file to your report.
