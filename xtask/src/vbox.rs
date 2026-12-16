//! VirtualBox: the VM, its sessions and suites.

use super::*;

/// `target/dist/os-VERSION/`: the OVA (OVF + streamOptimized VMDK of a 256 MiB
/// disk with the system installed), release notes, changelog, licences, SHA-256 sums. Made
/// without VirtualBox: `qemu-img` and `tar`. The disk is the same on every build.
/// the user's own VirtualBox VM, `seOS (mine)`, made once from the release OVA. Its
/// disk is in VirtualBox's folder, apart from the tests' VM `seOS`, whose disk every test makes
/// anew. Later runs only start it, so what was saved stays. `--fresh`: a new one from a new
/// release (what was saved goes).
pub(crate) fn vbox_mine(fresh: bool) -> Result {
    const MINE: &str = "seOS (mine)";
    let state = || {
        let out = Command::new("VBoxManage")
            .args(["showvminfo", MINE, "--machinereadable"])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
            l.strip_prefix("VMState=")
                .map(|v| v.trim_matches('"').to_string())
        })
    };
    if fresh && state().is_some() {
        vbox_quiet(&["controlvm", MINE, "poweroff"]);
        while state().is_some_and(|s| s != "poweroff" && s != "aborted") {
            thread::sleep(Duration::from_millis(200));
        }
        vbox(&["unregistervm", MINE, "--delete"])?;
    }
    if state().is_none() {
        make_release()?;
        let ova = root().join(format!("target/dist/os-{VERSION}/os-{VERSION}.ova"));
        vbox(&[
            "import",
            &ova.display().to_string(),
            "--vsys",
            "0",
            "--vmname",
            MINE,
        ])?;
    }
    vbox(&["startvm", MINE])
}

pub(crate) fn vbox(args: &[&str]) -> Result {
    sh(Command::new("VBoxManage").args(args).stdout(Stdio::null()))
}

/// Best-effort VBoxManage call (cleanup that may have nothing to do): no output, result ignored.
pub(crate) fn vbox_quiet(args: &[&str]) {
    let _ = Command::new("VBoxManage")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Creates the VirtualBox VM with the README section 6 device set. kernel/vbox-arm.dts was
/// dumped from exactly this configuration: change both together (ADR-16).
pub(crate) fn vbox_create() -> Result {
    vbox(&[
        "createvm",
        "--name",
        VM,
        "--platform-architecture=arm",
        "--ostype",
        "Other_arm64",
        "--register",
    ])?;
    vbox(&[
        "modifyvm",
        VM,
        "--chipset=armv8virtual",
        "--firmware=efi",
        "--memory=1024",
        "--cpus=1",
        "--graphicscontroller=qemuramfb",
        "--vram=16",
        "--nic1=nat",
        "--nic-type1=virtio",
        // Only this Mac reaches the guest's web server, not the whole network.
        "--natpf1=http,tcp,127.0.0.1,8080,,80",
        "--usb-xhci=on",
        "--mouse=usbtablet",
        "--keyboard=usb",
        "--audio-enabled=off",
        "--uart1=0x3f8",
        "4",
        "--uart-mode1=tcpserver",
        VBOX_SERIAL_PORT,
    ])?;
    vbox(&[
        "storagectl",
        VM,
        "--name",
        "NVMe",
        "--add",
        "pcie",
        "--controller",
        "NVMe",
        "--portcount",
        "1",
    ])?;
    println!("created VM {VM}; serial console on tcp://127.0.0.1:{VBOX_SERIAL_PORT}");
    Ok(())
}

/// A field of `VBoxManage showvminfo --machinereadable` (`None` if the VM does not exist).
pub(crate) fn vm_info(key: &str) -> Option<String> {
    let out = Command::new("VBoxManage")
        .args(["showvminfo", VM, "--machinereadable"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let prefix = format!("{key}=");
    text.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .map(|v| v.trim_matches('"').to_owned())
}

/// Rebuilds the disk, (re)attaches it as the VM's NVMe disk and starts the VM.
pub(crate) fn vbox_run(release: bool, kind: Option<&str>, selftest: bool) -> Result {
    let disk = image(Platform::Vbox, release, selftest)?;
    match vm_info("VMState").as_deref() {
        None => vbox_create()?,
        // Swapping the disk of a running, paused or saved VM would destroy its state.
        Some("poweroff" | "aborted") => {}
        Some(state) => {
            return Err(format!(
                "VM {VM} is {state}; stop it first: VBoxManage controlvm {VM} poweroff"
            ));
        }
    }
    let vdi = disk.with_extension("vdi");
    let vdi_s = vdi.display().to_string();
    let slot = [
        "storageattach",
        VM,
        "--storagectl",
        "NVMe",
        "--port",
        "0",
        "--device",
        "0",
    ];
    vbox_quiet(&[&slot[..], &["--medium", "none"]].concat());
    vbox_quiet(&["closemedium", "disk", &vdi_s, "--delete"]);
    let _ = fs::remove_file(&vdi);
    vbox(&[
        "convertfromraw",
        &disk.display().to_string(),
        &vdi_s,
        "--format",
        "VDI",
    ])?;
    vbox(&[&slot[..], &["--type", "hdd", "--medium", &vdi_s]].concat())?;
    // VMs made wrote their serial port to a file; console input needs TCP.
    vbox(&[
        "modifyvm",
        VM,
        "--uart-mode1",
        "tcpserver",
        VBOX_SERIAL_PORT,
    ])?;
    // VMs made have no port forwarding for httpd (host 8080 -> guest 80).
    // 8443 for httpd --tls; 18481 and 18482 for the firewall test.
    for (name, rule) in [
        ("http", "http,tcp,127.0.0.1,8080,,80"),
        ("https", "https,tcp,127.0.0.1,8443,,8443"),
        ("ssh", "ssh,tcp,127.0.0.1,2222,,22"),
        ("fwtest", "fwtest,tcp,127.0.0.1,18481,,81"),
        ("fwtest2", "fwtest2,tcp,127.0.0.1,18482,,82"),
    ] {
        vbox_quiet(&["modifyvm", VM, "--natpf1", "delete", name]);
        vbox(&["modifyvm", VM, "--natpf1", rule])?;
    }
    nic_trace(true)?;
    vbox(&["startvm", VM, "--type", kind.unwrap_or("gui")])?;
    println!("serial console: nc 127.0.0.1 {VBOX_SERIAL_PORT}");
    Ok(())
}

/// Boots the VM headless and runs the boot test and the demo over its serial port, with
/// console input (the VirtualBox check), then the power button test. The output goes
/// to logs/ (`log_dir`).
pub(crate) fn vbox_test() -> Result {
    SESSION_SECS.store(DEMO_TIMEOUT.as_secs(), Ordering::Relaxed);
    tls_server()?;
    let start = Instant::now();
    let (typed, junk) = (typed_input(), junk_input());
    let log = vbox_session(
        "vbox-demo",
        Some(true),
        &demo_steps(
            &typed,
            &junk,
            if headless() {
                headless_usb_steps(Target::Vbox)
            } else {
                vbox_usb_steps()
            },
            Vec::new(),
            Vec::new(),
        ),
    )?;
    if !headless() {
        check_desktop_ram(&log)?;
        check_window_moves(&log)?;
    }
    check_clock(&log)?;
    check_df(&log)?;
    check_usb_ready(&log)?;
    check_keygen(&log)?;
    for (k, v) in metrics(&log) {
        println!("{k}={v}");
    }
    println!("vbox test: PASS ({:.1}s)", start.elapsed().as_secs_f64());
    // The VM's disk, converted back to raw, holds the demo's file and passes the host's fsck.
    let note = vbox_host_check("/docs/note.txt")?;
    if note != "xin chao\n" {
        return Err(format!("/docs/note.txt on the VM's disk holds {note:?}"));
    }
    println!("disk check on the host: PASS (e2fsck clean, /docs/note.txt read back)");
    let press = || vbox(&["controlvm", VM, "acpipowerbutton"]);
    vbox_session("vbox-power-button", None, &power_button_steps(&press))?;
    println!("power button test: PASS");
    // `vbox_session` ends with `controlvm poweroff`, a power cut.
    power_cut_during_writes(
        &|name, steps| vbox_session(&format!("vbox-{name}"), None, steps).map(drop),
        &vbox_host_check,
    )?;
    // ADR-61: VirtualBox has no hardware watchdog, the software one resets it.
    watchdog_tests(
        &|name, steps| vbox_session(&format!("vbox-{name}"), None, steps).map(drop),
        false,
    )?;
    update_tests(
        &|name, steps| vbox_session(&format!("vbox-{name}"), None, steps).map(drop),
        &vbox_host_check,
    )
}

/// ADR-60, 45 (ADR-61): `init` hangs (test builds), so `svcmgr`'s next call to it
/// never returns and nobody feeds the watchdogs: the software one resets the machine 45 s
/// later; with it stopped (`wdtest hw`, `hardware`: QEMU), the hardware one within its minute.
/// The machine boots again to the login prompt.
pub(crate) fn watchdog_tests(run: &dyn Fn(&str, &[Step]) -> Result, hardware: bool) -> Result {
    let cases = [
        ("watchdog", "wdtest\r", 40..56),
        ("watchdog-hw", "wdtest hw\r", 56..75),
    ];
    for (name, cmd, after) in cases.into_iter().take(if hardware { 2 } else { 1 }) {
        let hung = std::sync::Mutex::new(None::<Instant>);
        let took = std::sync::Mutex::new(Duration::ZERO);
        let mark = || {
            *hung.lock().unwrap() = Some(Instant::now());
            Ok(())
        };
        let measure = || {
            *took.lock().unwrap() = hung.lock().unwrap().map_or(Duration::ZERO, |t| t.elapsed());
            Ok(())
        };
        run(
            name,
            &[
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send(cmd),
                Step::Expect("init hangs now"),
                Step::Do(&mark),
                Step::Expect("ELF-loader started"),
                Step::Do(&measure),
                Step::Expect("login: "),
            ],
        )?;
        let s = took.lock().unwrap().as_secs();
        if !after.contains(&s) {
            return Err(format!(
                "{name}: the reset came {s} s after init hung (expected {after:?} s)"
            ));
        }
        println!("{name} test: PASS (init hung; reset after {s} s, at the login prompt again)");
    }
    Ok(())
}

/// `host_check` on the VM's disk, converted to raw.
pub(crate) fn vbox_host_check(path: &str) -> Result<String> {
    let raw = root().join("target/vbox/disk-after.img");
    let _ = fs::remove_file(&raw);
    let (raw_s, vdi) = (
        raw.display().to_string(),
        root().join("target/vbox/disk.vdi").display().to_string(),
    );
    vbox(&["clonemedium", "disk", &vdi, &raw_s, "--format", "RAW"])?;
    let got = host_check(&raw, path);
    vbox_quiet(&["closemedium", "disk", &raw_s]);
    got
}

/// The release demo script (`docs/demo/mvp-script.md`) on a VM imported from `ova`, as a user
/// gets it. The VM `seOS` is replaced by the imported one, and deleted at the end (`vbox-test`
/// makes its own again).
/// 1. As shipped (no serial port): Start to the login screen (budget 5 s), the screen against
///    its reference, then the power button: the VM is Powered Off.
/// 2. With the serial port on (to drive and check it): the ten steps, ending with Shut down in
///    the desktop's menu; started again, the saved files are there.
pub(crate) fn vbox_ova_test(ova: &Path) -> Result {
    host_server()?;
    if vm_info("VMState").is_some() {
        vbox_quiet(&["controlvm", VM, "poweroff"]);
        while vm_info("VMState").is_some_and(|s| s != "poweroff" && s != "aborted") {
            thread::sleep(Duration::from_millis(200));
        }
        vbox(&["unregistervm", VM, "--delete"])?;
    }
    let t = Instant::now();
    vbox(&[
        "import",
        &ova.display().to_string(),
        "--vsys",
        "0",
        "--vmname",
        VM,
    ])?;
    println!("METRIC ova_import_ms={}", t.elapsed().as_millis());
    // Step 1: Start → the login screen, without any serial port.
    let t = Instant::now();
    vbox(&["startvm", VM, "--type", "headless"])?;
    let wait_login = "import time\n\
         d = s.console.display\n\
         t = time.time()\n\
         found = False\n\
         while time.time() - t < 60 and not found:\n    \
         try:\n        \
         w, h, _, _, _, _ = d.getScreenResolution(0)\n        \
         if w == 1920:\n            \
         px = bytes(d.takeScreenShotToArray(0, w, h, m.constants.BitmapFormat_BGR0))\n            \
         i = (450 * w + 960) * 4\n            \
         found = (px[i + 2], px[i + 1], px[i]) == (0xfc, 0xf6, 0xe9)\n    \
         except Exception:\n        \
         pass\n    \
         time.sleep(0.05)\n\
         assert found, 'no login screen in 60 s'";
    let mut waited = vbox_python(wait_login);
    for _ in 0..20 {
        // The session lock fails while the VM is still powering on.
        if waited.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
        waited = vbox_python(wait_login);
    }
    waited?;
    let ms = t.elapsed().as_millis();
    println!("METRIC vbox_start_to_login_ms={ms} (budget 5000)");
    check_screen("vbox", "login")?;
    vbox_idle_cpu()?;
    vbox(&["controlvm", VM, "acpipowerbutton"])?;
    let off = Instant::now();
    while vm_info("VMState").is_some_and(|s| s != "poweroff") {
        if off.elapsed() > Duration::from_secs(30) {
            return Err("the power button did not power the VM off in 30 s".into());
        }
        thread::sleep(Duration::from_millis(200));
    }
    println!(
        "power button: Powered Off after {} ms",
        off.elapsed().as_millis()
    );
    if ms > 5000 {
        return Err(format!("Start to the login screen took {ms} ms: over 5 s"));
    }
    // Step 2: the release demo script, driven through the serial port.
    vbox(&["modifyvm", VM, "--uart1", "0x3f8", "4"])?;
    vbox(&[
        "modifyvm",
        VM,
        "--uart-mode1",
        "tcpserver",
        VBOX_SERIAL_PORT,
    ])?;
    let log = vbox_session("mvp", None, &mvp_steps(Target::Vbox))?;
    check_desktop_ram(&log)?;
    // No window-move check: a release build prints no METRIC lines; `test` and
    // `vbox-test` check it on test builds.
    vbox_session("mvp-again", None, &mvp_again_steps())?;
    println!("release demo script on the OVA: PASS");
    vbox(&["unregistervm", VM, "--delete"])
}

/// The ten steps of the release demo script (`docs/demo/mvp-script.md`) on a release system, driven
/// through the serial console and the USB keyboard and tablet.
pub(crate) fn mvp_steps(t: Target) -> Vec<Step<'static>> {
    let mut steps = vec![
        // 2. alice logs in; a wrong password is refused. (First login: a new password.)
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("wrong\r"),
        Step::Expect("Login incorrect"),
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("alice\r"),
        Step::Expect("New password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("/home/alice> "),
        // 3. The desktop: taskbar, clock, the menu button.
        pause(1000),
        screen(t.name(), "mvp-desktop"),
    ];
    if t == Target::Vbox {
        // README budget: the Mac's CPU while the VM idles at the desktop.
        steps.push(Step::Do(&vbox_idle_cpu));
    }
    // 4. Terminal: files, pipes, redirection, processes (output into a file read back here).
    steps.extend(open_app(t, 0));
    steps.push(type_text(
        t,
        "mkdir work; cd work; echo hi > a.txt; cp a.txt b.txt; mv b.txt c.txt; rm c.txt\n",
    ));
    steps.push(type_text(
        t,
        "ls | grep txt > /tmp/s4; cat a.txt >> /tmp/s4; ps >> /tmp/s4; kill 99999 2> /tmp/k\n",
    ));
    steps.extend([
        Step::Send("cat /tmp/s4 /tmp/k\r"),
        Step::Expect("a.txt"),
        Step::Expect("hi"),
        Step::Expect("session"),
        Step::Expect("no such process"),
        Step::Expect("> "),
    ]);
    // 5. Text Editor: write and save; File Manager shows the file.
    steps.extend(open_app(t, 1));
    steps.extend([
        type_text(t, "xin chao seOS\n"),
        ctrl_s(t),
        type_text(t, "ghichu.txt\n"),
    ]);
    steps.extend(check_file("/home/alice/ghichu.txt", "xin chao seOS"));
    steps.extend(open_app(t, 2));
    steps.push(screen(t.name(), "mvp-files"));
    // 6. The network through NAT: ping, and a web page fetched from the host.
    steps.extend([
        Step::Send("ping -c 2 10.0.2.2\r"),
        Step::Expect("2 received"),
        Step::Expect("> "),
        Step::Send("fetch -o /tmp/page http://10.0.2.2:18081/bytes/1000 && wc -c < /tmp/page\r"),
        Step::Expect("1000"),
        Step::Expect("> "),
        // 7. A program that crashes, one that eats its memory: only they end.
        Step::Send("crash\r"),
        Step::Expect("data access fault"),
        Step::Expect("> "),
        Step::Send("hog 15\r"),
        Step::Expect("hog: out of memory after"),
        Step::Expect("> "),
        Step::Send("echo still running\r"),
        Step::Expect("still running"),
        Step::Expect("> "),
        // 8. bob's file: permission denied.
        Step::Send("cat /home/bob/notes.txt\r"),
        Step::Expect("permission denied"),
        Step::Expect("> "),
        // 9. System Info; RAM within budget (also `free`); windows move at 60 fps.
        Step::Send("echo DESKTOP_RAM; free\r"),
        Step::Expect("DESKTOP_RAM"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
    ]);
    steps.extend(open_app(t, 3));
    // System Info is the fourth window here: content at (200, 168), its title bar 26 px above.
    const AROUND: &[(u32, u32)] = &[(500, 155), (800, 400), (1100, 600), (500, 155)];
    steps.extend([
        drag(t, AROUND),
        // 10. Shut down from the menu: the VM powers off.
        click(t, 1870, 1063),
        click(t, 1750, 1025),
        Step::Off,
    ]);
    steps
}

/// Step 10, after starting again: alice's files are still there.
pub(crate) fn mvp_again_steps() -> Vec<Step<'static>> {
    vec![
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("/home/alice> "),
        Step::Send("cat ghichu.txt work/a.txt\r"),
        Step::Expect("xin chao seOS"),
        Step::Expect("hi"),
        Step::Expect("> "),
    ]
}

/// Starts the VM headless (rebuilding its disk when `rebuild`) and runs `steps` on its serial
/// port. The VM is powered off afterwards in any case.
/// `rebuild`: `Some(selftest)` makes a fresh disk first (a test build or not); `None` boots the
/// disk as it is.
pub(crate) fn vbox_session(log: &str, rebuild: Option<bool>, steps: &[Step]) -> Result<String> {
    if let Some(selftest) = rebuild {
        vbox_run(false, Some("headless"), selftest)?;
    } else {
        nic_trace(true)?;
        vbox(&["startvm", VM, "--type", "headless"])?;
    }
    let booted = Instant::now();
    let addr = format!("127.0.0.1:{VBOX_SERIAL_PORT}");
    let console = loop {
        match std::net::TcpStream::connect(&addr) {
            Ok(c) => break Ok(c),
            Err(_) if booted.elapsed() < Duration::from_secs(30) => {
                thread::sleep(Duration::from_millis(200))
            }
            Err(e) => break Err(format!("VM serial port {addr}: {e}")),
        }
    };
    let result = console.and_then(|mut input| {
        let output = input.try_clone().map_err(|e| e.to_string())?;
        // VirtualBox stops the VM on an emulation assertion; say so instead of waiting it out.
        let mut alive = || match vm_info("VMState").filter(|s| s != "running") {
            Some(state) => {
                let logs = vm_info("LogFldr").unwrap_or_default();
                Err(format!("VM stopped ({state}); see {logs}/VBox.log"))
            }
            None => Ok(()),
        };
        drive(log, output, &mut input, steps, &mut alive)
    });
    vbox_quiet(&["controlvm", VM, "poweroff"]);
    // The next start fails while the VM is still shutting down.
    while vm_info("VMState").is_some_and(|s| s != "poweroff" && s != "aborted") {
        thread::sleep(Duration::from_millis(200));
    }
    // VirtualBox's own log (its NAT, its devices) beside ours: it keeps only the last four
    // runs, and the guest cannot see why the NAT reached nothing outside (3 runs in 102).
    if let Some(dir) = vm_info("LogFldr") {
        let _ = fs::copy(
            Path::new(&dir).join("VBox.log"),
            log_dir().join(format!("{log}-VBox.log")),
        );
    }
    // The card's traffic is evidence for a failure only (a full run writes hundreds of MB).
    let trace = log_dir().join("vbox-nic.pcap");
    if result.is_ok() {
        let _ = fs::remove_file(&trace);
    } else if trace.exists() {
        let _ = fs::rename(&trace, log_dir().join(format!("{log}-nic.pcap")));
    }
    nic_trace(false)?;
    result
}

/// VirtualBox records the first card's frames on the host side (`vbox-nic.pcap`
/// in the log directory), to tell a fetch that never reached the host (2 runs in 47, nothing in
/// `host-server.log`) from a guest that never sent it. Off again once the session ends.
pub(crate) fn nic_trace(on: bool) -> Result {
    let file = log_dir().join("vbox-nic.pcap").display().to_string();
    let mut args = vec!["modifyvm", VM, "--nictrace1", if on { "on" } else { "off" }];
    if on {
        // VirtualBox will not create the directory (soak reached here before anything wrote it).
        fs::create_dir_all(log_dir()).map_err(|e| e.to_string())?;
        args.extend(["--nictracefile1", &file]);
    }
    vbox(&args)
}

/// The reply times in `ping`'s output (`time=0.080 ms`), in µs from its three decimals.
pub(crate) fn ping_times(text: &str) -> Vec<u64> {
    let us = |t: &str| {
        let (ms, frac) = t.split_once('.').unwrap_or((t, "0"));
        ms.parse::<u64>().unwrap_or(u64::MAX).saturating_mul(1000)
            + frac.parse::<u64>().unwrap_or(0)
    };
    text.split("time=")
        .skip(1)
        .filter_map(|r| r.split_once(" ms").map(|(t, _)| us(t)))
        .collect()
}

/// `qemu-img` puts a random content id (`CID=` and 8 hex digits) in the VMDK's descriptor; a
/// fixed one, from the version, makes two builds of one commit give the same OVA, byte for byte.
pub(crate) fn fix_vmdk_cid(vmdk: &Path) -> Result {
    let mut data = fs::read(vmdk).map_err(|e| format!("{}: {e}", vmdk.display()))?;
    let at = data
        .windows(5)
        .position(|w| w == b"\nCID=")
        .ok_or("no CID in the VMDK descriptor")?
        + 5;
    let mut id = [0u8; 4];
    fixed_bytes("vmdk cid", &mut id);
    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    data[at..at + 8].copy_from_slice(hex.as_bytes());
    fs::write(vmdk, data).map_err(|e| e.to_string())
}
