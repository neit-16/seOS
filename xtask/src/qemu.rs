//! QEMU: the machine's command line, its monitor and QMP, input events, its device tree.

use super::*;

/// `timers --tcg`: QEMU emulates the CPU, without the host's hypervisor.
pub(crate) static TCG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--pcap` on `chaos-one`/`timers`: QEMU dumps card 0's frames (`qemu_machine`).
pub(crate) static PCAP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// QEMU's card 0: virtio-net, or `--e1000e` an Intel 82574L, `--igb` an 82576.
pub(crate) static NIC0: std::sync::OnceLock<&str> = std::sync::OnceLock::new();

/// Hardware acceleration for an aarch64 guest on this host, if any.
pub(crate) fn accel() -> Option<&'static str> {
    if TCG.load(Ordering::Relaxed) {
        None
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("hvf")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64"))
        && Path::new("/dev/kvm").exists()
    {
        Some("kvm")
    } else {
        None
    }
}

/// The disk QEMU attaches as an NVMe drive for `test`, `budget`, `bench`...: each starts from
/// a fresh one.
pub(crate) fn qemu_disk() -> PathBuf {
    root().join("target/qemu/disk.img")
}

/// The USB stick's image: 1 MiB holding byte `i % 251` at offset `i` (`usbtest` reads it).
pub(crate) fn usb_stick() -> PathBuf {
    let path = root().join("target/qemu/usb-stick.img");
    let data: Vec<u8> = (0..1 << 20).map(|i: usize| (i % 251) as u8).collect();
    if fs::read(&path).ok().as_ref() != Some(&data) {
        let _ = fs::create_dir_all(path.parent().unwrap());
        let _ = fs::write(&path, data);
    }
    path
}

/// `run`'s own disk: kept between boots, made when missing; `run --fresh` and
/// `cargo xtask disk` make a new one. Apart from the tests' disk, which they make anew each
/// time: what was saved under `run` stayed only until the next test.
pub(crate) fn run_disk() -> PathBuf {
    root().join("target/qemu/my-disk.img")
}

/// The machine QEMU emulates, with `machine` added to the `-machine` options. The same
/// arguments dump the device tree the kernel is built with (ADR-16): the PCIe layout depends on
/// the accelerator (Hypervisor.framework guests get the low ECAM at 0x3f000000, TCG the high one).
pub(crate) fn qemu_machine(disk: &Path, machine: &str) -> Command {
    let mut cmd = Command::new("qemu-system-aarch64");
    // Assured (ADR-53): the kernel at EL2, as every verified aarch64 configuration.
    let el2 = if assured() { ",virtualization=on" } else { "" };
    let iommu = if IOMMU.load(Ordering::Relaxed) {
        // Stage 2 (ADR-59): dmaguard gives each device its zones, no context descriptors.
        cmd.args(["-global", "arm-smmuv3.stage=2"]);
        ",iommu=smmuv3"
    } else {
        ""
    };
    cmd.args(["-machine", &format!("virt,gic-version=3{el2}{iommu}{machine}")])
        .args(["-m", &format!("{}M", QEMU_MIB.load(Ordering::Relaxed))])
        // the screen, as on VirtualBox (QemuRamFB). No window unless `window` adds
        // one; tests read the screen with `screendump`.
        .args(["-device", "ramfb", "-display", "none"])
        .arg("-drive")
        .arg(format!("file={},if=none,id=d0,format=raw", disk.display()))
        // `--sd`, the same disk as an SD card (SDHC: over 2 GB, SDSC below).
        // Dumping the DTB (no PCI device is in it) may come before the disk is made at a size
        // QEMU takes for an SD card: no card then.
        .args(if sd() && machine.contains("dumpdtb") {
            ["-device", "sdhci-pci,addr=0x2"].as_slice()
        } else if sd() {
            ["-device", "sdhci-pci,addr=0x2", "-device", "sd-card,drive=d0"].as_slice()
        } else {
            ["-device", "nvme,drive=d0,serial=os0,addr=0x2"].as_slice()
        })
        // user-mode networking like VirtualBox's NAT, with the guest's port 80 at
        // the host's 8080. Slot 6 shares slot 2's INTx line, as the NIC and the disk do on
        // VirtualBox, so the shared-interrupt path runs on both targets (ADR-24).
        // Dumping the DTB needs no port (it must not fail while a VM holds 8080).
        .arg("-netdev")
        .arg(if machine.contains("dumpdtb") {
            "user,id=n0"
        } else {
            // UDP 5353 for asking the guest's mDNS responder from the host.
            "user,id=n0,hostfwd=tcp::8080-:80,hostfwd=tcp::8443-:8443,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=tcp:127.0.0.1:18481-:81,hostfwd=tcp:127.0.0.1:18482-:82,hostfwd=udp:127.0.0.1:15353-:5353"
        })
        // `romfile=`: no iPXE option ROM on the Intel cards (x86 code the firmware cannot run).
        .args(["-device", NIC0.get().copied().unwrap_or("virtio-net-pci,netdev=n0,addr=0x6")]);
    // `--pcap`: card 0's frames, headers only, to `logs/<run>/qemu-n0.pcap`.
    if PCAP.load(Ordering::Relaxed) {
        let file = log_dir().join("qemu-n0.pcap");
        let _ = fs::create_dir_all(log_dir());
        cmd.arg("-object").arg(format!(
            "filter-dump,id=dump0,netdev=n0,file={},maxlen=128",
            file.display()
        ));
    }
    cmd
        // a second card, on virtio-mmio and its own network:
        // eth1, 10.0.3.15, the host at 10.0.3.2; its SSH port at the host's 2223.
        .arg("-netdev")
        .arg(if machine.contains("dumpdtb") {
            "user,id=n1,net=10.0.3.0/24"
        } else {
            "user,id=n1,net=10.0.3.0/24,hostfwd=tcp:127.0.0.1:2223-:22"
        })
        .args(["-device", "virtio-net-device,netdev=n1"])
        // ADR-51: version 2 (not legacy): its queues in separate areas, which
        // dmaguard checks.
        .args(["-global", "virtio-mmio.force-legacy=false"])
        // the host's random generator (`devices` mixes 64 bytes in at start).
        .args([
            "-device",
            if IOMMU.load(Ordering::Relaxed) {
                "virtio-rng-pci,addr=0x4,disable-legacy=on,iommu_platform=on"
            } else {
                "virtio-rng-pci,addr=0x4"
            },
        ])
        // ADR-60: a hardware watchdog (Intel 6300ESB), fed by svcmgr.
        .args(["-device", "i6300esb,addr=0x8"])
        .args([
            "-watchdog-action",
            if WATCHDOG_PAUSE.load(Ordering::Relaxed) {
                "pause"
            } else {
                "reset"
            },
        ])
        // USB keyboard and tablet on an xHCI controller (slot 3: a line of its own).
        .args([
            "-device",
            // 8 USB 2 ports (QEMU's default 4 made it add a hub for the fourth
            // low or full speed device); they come after the 4 USB 3 ones, so the keyboard
            // stays on port 5.
            "qemu-xhci,addr=0x3,p2=8",
            "-device",
            "usb-kbd,id=kbd",
            "-device",
            "usb-tablet",
        ])
        // a USB stick (mass storage, bulk-only SCSI) and a USB network adapter
        // (whose status endpoint never has data: timeouts) for the USB pipes' test
        // (`usbtest`), after the keyboard and tablet so their ports stay the same.
        .arg("-drive")
        .arg(format!(
            "file={},if=none,id=u0,format=raw",
            usb_stick().display()
        ))
        .args(["-device", "usb-storage,drive=u0"])
        .args(["-netdev", "user,id=u1", "-device", "usb-net,netdev=u1"]);
    match accel() {
        Some(accel) => cmd.args(["-accel", accel, "-cpu", "host"]),
        None => cmd.args(["-cpu", "cortex-a72"]),
    };
    cmd
}

pub(crate) fn qemu(loader: &Path) -> Command {
    let mut cmd = qemu_machine(&run_disk(), "");
    cmd.args(["-serial", "mon:stdio", "-kernel"]).arg(loader);
    window(cmd)
}

/// A window showing the screen (`run`); the last `-display` wins.
pub(crate) fn window(mut cmd: Command) -> Command {
    cmd.args(["-display", "cocoa"]);
    cmd
}

/// The test harness's monitor: a TCP port of its own. On the shared console (`mon:stdio`),
/// QEMU stops draining the guest's UART while the monitor has the keyboard, and a guest that
/// prints then waits.
pub(crate) const QEMU_MONITOR: &str = "127.0.0.1:45454";
/// QMP: the only way to send absolute pointer motion (the monitor's `mouse_move` is relative).
pub(crate) const QEMU_QMP: &str = "127.0.0.1:45455";

/// QEMU booting `disk` through UEFI: QEMU's own edk2 build (found in its data directory) runs
/// `\EFI\BOOT\BOOTAA64.EFI`, as VirtualBox's firmware does. The firmware assigns the PCI BARs.
/// `acpi=off`: with firmware and ACPI, QEMU makes an ACPI GED in place of the PL061
/// the built-in device tree describes. `devices` then read nothing there: 0 under
/// Hypervisor.framework, an external abort under TCG (the assured UEFI boot, ADR-53).
pub(crate) fn qemu_efi(disk: &Path) -> Command {
    let mut cmd = qemu_machine(disk, ",acpi=off");
    cmd.args(["-bios", "edk2-aarch64-code.fd"]);
    cmd
}

pub(crate) fn qemu_test(loader: &Path) -> Command {
    let mut cmd = qemu_machine(&qemu_disk(), "");
    cmd.arg("-kernel").arg(loader);
    cmd
}

/// The test harness's console, monitor and QMP on a QEMU command.
pub(crate) fn test_io(mut cmd: Command) -> Command {
    cmd.args(["-serial", "stdio", "-monitor"])
        .arg(format!("tcp:{QEMU_MONITOR},server=on,wait=off"))
        .arg("-qmp")
        .arg(format!("tcp:{QEMU_QMP},server=on,wait=off"));
    cmd
}

/// Sends `events` (QMP `InputEvent`s, a JSON list) to the test QEMU's input devices.
pub(crate) fn qemu_input(events: &str) -> Result {
    qmp(&format!(
        r#"{{"execute":"input-send-event","arguments":{{"events":{events}}}}}"#
    ))
}

/// Runs one QMP command on the QEMU being tested.
pub(crate) fn qmp(command: &str) -> Result {
    use std::io::BufRead;
    let qmp = std::net::TcpStream::connect(QEMU_QMP).map_err(|e| format!("QEMU QMP: {e}"))?;
    qmp.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut lines = std::io::BufReader::new(qmp.try_clone().map_err(|e| e.to_string())?).lines();
    let mut out = qmp;
    // Each command answers with a `return` or an `error` line; asynchronous events may come first.
    let mut call = |cmd: String| -> Result {
        writeln!(out, "{cmd}").map_err(|e| e.to_string())?;
        loop {
            let line = lines
                .next()
                .ok_or("QEMU QMP closed")?
                .map_err(|e| format!("QEMU QMP: {e}"))?;
            if line.contains("\"error\"") {
                return Err(format!("QEMU QMP: {line}"));
            }
            if line.contains("\"return\"") {
                return Ok(());
            }
        }
    };
    call(r#"{"execute":"qmp_capabilities"}"#.into())?;
    call(command.into())
}

/// A step that sends QMP input `events` to the test QEMU.
pub(crate) fn input(events: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || qemu_input(events))))
}

/// Runs one command on the monitor of the QEMU being tested.
pub(crate) fn qemu_monitor(command: &str) -> Result {
    qemu_monitor_text(command).map(drop)
}

/// `qemu_monitor`, returning what the command printed.
pub(crate) fn qemu_monitor_text(command: &str) -> Result<String> {
    use std::io::{Read, Write};
    let mut m =
        std::net::TcpStream::connect(QEMU_MONITOR).map_err(|e| format!("QEMU monitor: {e}"))?;
    m.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut seen = Vec::new();
    let mut prompt = |m: &mut std::net::TcpStream| -> Result<String> {
        let mut b = [0u8; 256];
        while !String::from_utf8_lossy(&seen).contains("(qemu)") {
            let n = m.read(&mut b).map_err(|e| format!("QEMU monitor: {e}"))?;
            if n == 0 {
                return Err("QEMU monitor closed".into());
            }
            seen.extend_from_slice(&b[..n]);
        }
        let text = String::from_utf8_lossy(&seen).into_owned();
        seen.clear();
        Ok(text)
    };
    prompt(&mut m)?;
    writeln!(m, "{command}").map_err(|e| e.to_string())?;
    prompt(&mut m)
}

/// A step that runs `command` on the test QEMU's monitor.
pub(crate) fn monitor(command: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || qemu_monitor(command))))
}

pub(crate) fn qemu_dtb() -> PathBuf {
    let assured = if assured() { "-assured" } else { "" };
    root().join(format!("target/qemu{}{assured}/qemu.dtb", mem_suffix()))
}

/// Dumps the device tree of the machine `qemu()` runs; rewritten only when it changed, since a
/// new file makes the kernel reconfigure and rebuild.
pub(crate) fn dump_qemu_dtb() -> Result {
    let dtb = qemu_dtb();
    let fresh = dtb.with_extension("dtb.new");
    let _ = fs::create_dir_all(dtb.parent().unwrap());
    sh(qemu_machine(&qemu_disk(), &format!(",dumpdtb={}", fresh.display())).stdout(Stdio::null()))?;
    let new = fs::read(&fresh).map_err(|e| format!("{}: {e}", fresh.display()))?;
    if fs::read(&dtb).ok().as_ref() != Some(&new) {
        fs::write(&dtb, new).map_err(|e| e.to_string())?;
    }
    let _ = fs::remove_file(fresh);
    Ok(())
}
