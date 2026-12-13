# Updating seOS over the network

A seOS disk holds two copies of the system, slots A and B (ADR-62). One runs. An update is written to the other, and the machine tries it. If the new system does not come up well, the machine goes back to the old one on its own. Your files in `/etc`, `/home`, `/root`, `/var` and `/usr/local` are on a separate data partition, and an update keeps them.

These disks start with seOS 0.7. A disk made before 0.7 must be installed once more.

## Make a bundle (on the build machine)

```sh
cargo xtask update-bundle --platform vbox        # or qemu-efi
```

This writes `target/dist/updates/seos-<version>-<platform>.upd` (about 10 MB). The bundle is signed with the release key, which `--key <file>` names, or with the development key.

**A machine accepts only bundles signed with the key built into it.**

## Apply it (on the machine, as root)

Push the bundle over SSH and apply it:

```sh
scp -P 2222 seos-0.7.0-vbox.upd root@127.0.0.1:/root/
ssh -p 2222 root@127.0.0.1 update apply /root/seos-0.7.0-vbox.upd
```

Or pull it over HTTP or HTTPS:

```sh
update fetch https://updates.example.com/seos-0.7.0-vbox.upd
```

`update apply` does five things:
1. It checks the bundle: the signer, the signature and every part. A bundle that is not exactly what was signed is refused before anything is written. So is a bundle of an older release than the one running: a signed old release may have holes fixed since. `update apply --downgrade <bundle>` installs it anyway, when you mean it (`update rollback` goes back to the other slot without it).
2. It writes the bundle to the slot not running.
3. It reads the bundle back from that slot and checks it again.
4. It puts that slot on trial.
5. It restarts the machine.

The running system is never written.

## What happens next

**The machine starts the new system on trial.** It gets two tries. About a minute after a good start, with no service crashing, `svcmgr` confirms it:

```text
svcmgr: slot B confirmed: seOS 0.7.0 starts from now on
```

**A try fails if any of these happens:**
- the firmware refuses the new image;
- the system hangs (the watchdog resets it);
- its services do not stay up for 5 minutes;
- the power goes.

**After two failed tries, the machine starts the old system again.** `update status` then says the trial failed.

**A power cut while writing changes nothing.** The half-written slot is marked as not whole, and the machine never starts it.

## Commands

| Command | What it does |
|---|---|
| `update status` | Both slots: version, which runs, which starts by default, on trial, trial failed, empty |
| `update verify <bundle>` | Checks a bundle without writing anything |
| `update apply [--downgrade] <bundle>` | Checks (an older release only with `--downgrade`), writes, reads back, tries the new system |
| `update fetch <url>` | Downloads a bundle with `fetch`, then applies it |
| `update rollback` | Tries the other slot's system again, if it is whole: the same trial, the same way back |

Example:

```text
/root> update status
slot A: seOS 0.6.0 (starts by default)
slot B: seOS 0.7.0 (running, on trial, not confirmed yet)
```

## Limits

- `/bin`, `/sbin` and `/usr` are read-only, because they belong to the running slot. Install your own programs in `/usr/local/bin`.
- A bundle is for one kind of machine (`vbox` or `qemu-efi`), because its boot image carries that machine's device tree. `update apply` refuses another machine's bundle (`update verify` shows which machine a bundle is for).
- A release is built with its update key (`SEOS_UPDATE_KEY`); `cargo xtask release` refuses to build one without it. Test builds trust the build machine's development key.
