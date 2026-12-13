//! Long runs: stress, chaos, timers, soak, fuzzing over the network.

use super::*;

/// it on QEMU (`-m 256M`, as CI): `stress` (10,000 programs, 100 open files, the disk
/// filled and emptied, 1,000 TCP connections), with free memory back within 2 %; then each
/// IPC server fuzzed for `fuzz_secs` by an ordinary user; then text mode in `-m 128M`.
/// one boot (QEMU, release build), then `line` run `n` times as root; every line
/// that reports a failure, and `net`'s DNS notes, are printed with their counts. For failures
/// too rare to catch in `test` (a DNS lookup failing in 2 runs of 39).
pub(crate) fn repeat(n: usize, line: &str) -> Result {
    let loader = build(Platform::Qemu, true, false)?;
    host_server()?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(600 + 15 * n as u64, Ordering::Relaxed);
    let cmd = format!("{line}; echo repeat-done\r");
    let mut steps = vec![
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
    ];
    for _ in 0..n {
        steps.extend([
            Step::Send(&cmd),
            Step::Expect("repeat-done"),
            Step::Expect("> "),
        ]);
    }
    let out = boot("repeat", &loader, &steps);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = out?;
    let mut seen: Vec<(String, usize)> = Vec::new();
    for l in out.lines().map(str::trim_end).filter(|l| {
        ["not found", "timed out", "refused", "error", "net: dns:"]
            .iter()
            .any(|w| l.contains(w))
    }) {
        match seen.iter_mut().find(|s| s.0 == l) {
            Some(s) => s.1 += 1,
            None => seen.push((l.to_string(), 1)),
        }
    }
    println!("repeat: {n} runs of {line:?}");
    for (l, k) in &seen {
        println!("{k:>5}  {l}");
    }
    Ok(())
}

pub(crate) fn stress(fuzz_secs: u64) -> Result {
    let loader = build(Platform::Qemu, true, false)?;
    host_server()?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(1800 + 6 * fuzz_secs, Ordering::Relaxed);
    let fuzz: Vec<String> = ["init", "devices", "fs", "net", "ui"]
        .iter()
        .enumerate()
        .map(|(i, s)| format!("fuzz {s} {fuzz_secs} {}\r", 1000 + i))
        .collect();
    let mut steps = vec![
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        // A small run first, so caches and pools that grow once are grown.
        Step::Send("stress 100\r"),
        Step::Expect("stress: done"),
        Step::Expect("> "),
        Step::Send("echo FREE_BEFORE; free\r"),
        Step::Expect("FREE_BEFORE"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
        Step::Send("stress\r"),
        Step::Expect("stress: done"),
        Step::Expect("> "),
        Step::Send("echo FREE_AFTER; free\r"),
        Step::Expect("FREE_AFTER"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
        Step::Send("exit\r"),
        Step::Expect("login: "),
        Step::Send("bob\r"),
        Step::Expect("Password: "),
        Step::Send("bob\r"),
        Step::Expect("New password: "),
        Step::Send("bob-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("bob-pw\r"),
        Step::Expect("/home/bob> "),
    ];
    for (cmd, name) in fuzz.iter().zip(["init", "devices", "fs", "net", "ui"]) {
        steps.push(Step::Send(cmd));
        steps.push(Step::Expect(match name {
            "init" => "FUZZ init: ",
            "devices" => "FUZZ devices: ",
            "fs" => "FUZZ fs: ",
            "net" => "FUZZ net: ",
            _ => "FUZZ ui: ",
        }));
        steps.push(Step::Expect("> "));
    }
    steps.extend([Step::Send("svc\r"), Step::Expect("> ")]);
    let out = boot("stress", &loader, &steps);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = out?;
    for l in out
        .lines()
        .filter(|l| l.starts_with("stress: ") || l.starts_with("fuzz "))
    {
        println!("{}", l.trim_end());
    }
    let (b_used, b_free) = free_after(&out, "FREE_BEFORE").ok_or("no FREE_BEFORE")?;
    let (a_used, a_free) = free_after(&out, "FREE_AFTER").ok_or("no FREE_AFTER")?;
    println!("memory: free {b_free} KiB before, {a_free} KiB after; used {b_used} -> {a_used} KiB");
    let mut failed: Vec<String> = Vec::new();
    if a_free + b_free / 50 < b_free {
        failed.push(format!(
            "free memory down by more than 2 % ({b_free} -> {a_free} KiB)"
        ));
    }
    for name in ["init", "devices", "fs", "net", "ui"] {
        if !out.contains(&format!("FUZZ {name}: PASS")) {
            failed.push(format!("fuzz {name}"));
        }
    }
    // -m 128M, text only (the README's "should have"): demo steps 2, 4, 7, 8, 10 on the serial console.
    QEMU_MIB.store(128, Ordering::Relaxed);
    let small = build(Platform::Qemu, true, false);
    disk_image(&qemu_disk(), None)?;
    let tiny = small.and_then(|loader| {
        boot_with(
            "small-128m",
            qemu_test(&loader),
            &[
                Step::Expect("login: "),
                Step::Send("alice\r"),
                Step::Expect("Password: "),
                Step::Send("alice\r"),
                Step::Expect("New password: "),
                Step::Send("alice-pw\r"),
                Step::Expect("Retype new password: "),
                Step::Send("alice-pw\r"),
                Step::Expect("/home/alice> "),
                Step::Send("mkdir w; echo hi > w/a.txt; ls w | grep txt; cat w/a.txt; ps\r"),
                Step::Expect("a.txt"),
                Step::Expect("hi"),
                Step::Expect("> "),
                Step::Send("crash\r"),
                Step::Expect("data access fault"),
                Step::Expect("> "),
                Step::Send("hog 15\r"),
                Step::Expect("hog: out of memory after"),
                Step::Expect("> "),
                Step::Send("cat /home/bob/notes.txt\r"),
                Step::Expect("permission denied"),
                Step::Expect("> "),
                Step::Send("exit\r"),
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect("Retype new password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send("echo SMALL_RAM; free; shutdown\r"),
                Step::Expect("SMALL_RAM"),
                Step::Expect(" KiB"),
                Step::Off,
            ],
        )
    });
    QEMU_MIB.store(QEMU_MEM_MIB, Ordering::Relaxed);
    match tiny {
        Ok(out) => println!(
            "-m 128M text mode: PASS ({} KiB used)",
            free_after(&out, "SMALL_RAM").map_or(0, |(u, _)| u)
        ),
        Err(e) => failed.push(format!("-m 128M: {e}")),
    }
    if failed.is_empty() {
        println!("STRESS: PASS");
        Ok(())
    } else {
        Err(format!("STRESS: FAIL: {}", failed.join("; ")))
    }
}

/// it, ADR-28: the Mac's CPU while seOS idles, over 30 s. Two numbers: the whole VM
/// process, and seOS's share, the time its virtual CPU ran (VirtualBox's counter
/// `/TM/CPU/00/cNsExecuting`: seOS's code and the exits it causes). The rest is VirtualBox's
/// own (its ramfb redraws the whole screen 50 times a second). The budget, 2 % of a core,
/// applies to seOS's share.
pub(crate) fn vbox_idle_cpu() -> Result {
    let pgrep = Command::new("pgrep")
        .args(["-f", &format!("VBoxHeadless --comment {VM} ")])
        .output()
        .map_err(|e| e.to_string())?;
    let pid = String::from_utf8_lossy(&pgrep.stdout)
        .split_whitespace()
        .next()
        .ok_or("no VBoxHeadless process")?
        .to_string();
    // `ps -o time`: [[DD-]HH:]MM:SS.cc of CPU used so far.
    let cpu = || -> Result<f64> {
        let out = Command::new("ps")
            .args(["-o", "time=", "-p", &pid])
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let secs = text
            .trim()
            .split(':')
            .try_fold(0.0, |acc, part| part.parse::<f64>().map(|v| acc * 60.0 + v))
            .map_err(|_| format!("ps time: {text:?}"))?;
        Ok(secs)
    };
    let executing = || -> Result<f64> {
        let out = Command::new("VBoxManage")
            .args([
                "debugvm",
                VM,
                "statistics",
                "--pattern",
                "/TM/CPU/00/cNsExecuting",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let ns: u64 = text
            .split("val=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("no cNsExecuting in {text:?}"))?;
        Ok(ns as f64 / 1e9)
    };
    let (c0, e0, t0, w0) = (
        cpu()?,
        executing()?,
        Instant::now(),
        std::time::SystemTime::now(),
    );
    thread::sleep(Duration::from_secs(30));
    let (c1, e1) = (cpu()?, executing()?);
    let secs = t0.elapsed().as_secs_f64();
    // A Mac that slept pauses the VM (`HostSuspend`): the numbers would mean nothing.
    let wall = w0.elapsed().map_or(secs, |d| d.as_secs_f64());
    if wall > secs + 2.0 {
        return Err("the Mac slept during the idle CPU measurement; run the test again".into());
    }
    let total = (c1 - c0) * 100.0 / secs;
    let seos = (e1 - e0) * 100.0 / secs;
    println!("METRIC vbox_idle_host_cpu_percent={total:.2} (VirtualBox included; ADR-28)");
    println!("METRIC seos_idle_cpu_percent={seos:.2} (budget 2)");
    if seos > 2.0 {
        return Err(format!(
            "idle seOS uses {seos:.2} % of a host CPU: over 2 %"
        ));
    }
    Ok(())
}

/// it soak on the VirtualBox dev VM (release build): `minutes` of random work by
/// `soak` on the serial shell, while a Terminal on the desktop gets random pointer moves, clicks
/// and typing (never on the taskbar, so nothing logs out or powers off).
/// `hours` of `soak` on a QEMU test build (root may end a service there)
/// with a random service, driver or WebAssembly module killed every 5 minutes (`soak … chaos`).
/// Passes on `SOAK: PASS`: no data error, every service back each time, memory given back.
pub(crate) fn chaos(hours: u64) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    let secs = hours * 3600;
    let out = long_run("chaos", secs, &format!("soak {secs} 38 chaos"), "SOAK: ")?;
    // The crashes, and soak's summary at the end.
    let lines: Vec<&str> = out.lines().filter(|l| l.contains("chaos:")).collect();
    for line in &lines {
        println!("{}", line.trim_end());
    }
    for line in out
        .lines()
        .filter(|l| l.contains("soak: ") && !l.contains(" min, "))
    {
        println!("{}", line.trim_end());
    }
    // A step stuck and freed later still fails (soak names it: `soak: stuck: ...`).
    for line in out.lines().filter(|l| l.contains("soak: stuck")) {
        println!("{}", line.trim_end());
    }
    if !out.contains("SOAK: PASS") || out.contains("soak: stuck") {
        return Err("chaos: SOAK: FAIL (see the log)".into());
    }
    println!("CHAOS {hours} h: PASS");
    Ok(())
}

/// `chaos-one <service> <minutes> <every s>`: soak killing that one service every
/// few seconds, to reproduce in minutes what `chaos` met once in hours.
pub(crate) fn chaos_one(service: &str, minutes: u64, every: u64) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    // svcmgr stops a service that ended 5 times in a minute (by design): a test that kills
    // more often only meets that.
    if every < 13 {
        return Err("chaos-one: every must be 13 s or more (svcmgr's 5 ends in a minute)".into());
    }
    let secs = minutes * 60;
    let out = long_run(
        "chaos-one",
        secs,
        &format!("soak {secs} 38 chaos={service}:{every}"),
        "SOAK: ",
    )?;
    for line in out
        .lines()
        .filter(|l| l.contains("soak: ") && !l.contains(" min, "))
    {
        println!("{}", line.trim_end());
    }
    if !out.contains("SOAK: PASS") || out.contains("soak: stuck") {
        return Err("chaos-one: SOAK: FAIL (see the log)".into());
    }
    println!("CHAOS-ONE {service} every {every} s, {minutes} min: PASS");
    Ok(())
}

/// `timers <minutes> [--tcg]`: the guest idles in short sleeps of random length;
/// every sleep's lateness, and how often `devices`' PL031 backup had to wake its timer (a
/// missed timer interrupt). Run on HVF and on TCG, it says which layer misses them.
pub(crate) fn timers(minutes: u64, tcg: bool) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    TCG.store(tcg, Ordering::Relaxed);
    let secs = minutes * 60;
    let out = long_run("timers", secs, &format!("timers {secs}"), "TIMERS: ");
    TCG.store(false, Ordering::Relaxed);
    let out = out?;
    for line in out.lines().filter(|l| l.contains("timers: ")) {
        println!("{}", line.trim_end());
    }
    if !out.contains("TIMERS: PASS") {
        return Err("timers: FAIL (see the log)".into());
    }
    println!(
        "TIMERS {minutes} min ({}): PASS",
        if tcg { "TCG" } else { "HVF" }
    );
    Ok(())
}

/// A fresh QEMU disk, root's first login, then `cmd` for about `secs`, until it prints `done`
/// and the prompt. A console silent for 3 minutes fails at once (`hang_capture`, then ssh).
pub(crate) fn long_run(log: &str, secs: u64, cmd: &str, done: &'static str) -> Result<String> {
    host_server()?;
    // Without the self-tests on TCG: their timing bounds are for a hardware-run vCPU (the
    // time slice measured 15.06 ms there, over the 15 ms bound).
    let tcg = TCG.load(Ordering::Relaxed);
    let loader = build(Platform::Qemu, false, !tcg)?;
    // A fresh disk, as every suite's (an older one may be another file system, or full).
    disk_image(&qemu_disk(), None)?;
    // Short until the command runs: a failed login fails in minutes, not after the whole night.
    // TCG boots many times slower.
    let login = if tcg { 3600 } else { 600 };
    SESSION_SECS.store(login, Ordering::Relaxed);
    let cmd: &'static str = Box::leak(format!("{cmd}\r").into_boxed_str());
    let out = boot(
        log,
        &loader,
        &[
            // The fresh disk's root must choose a new password at the first login.
            Step::Expect("login: "),
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root\r"),
            Step::Expect("New password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Retype new password: "),
            Step::Send("root-pw\r"),
            Step::Expect("/root> "),
            Step::Do(Box::leak(Box::new(move || {
                SESSION_SECS.store(login + secs + 900, Ordering::Relaxed);
                // soak prints every minute, and its crashes more often.
                QUIET_SECS.store(180, Ordering::Relaxed);
                Ok(())
            }))),
            Step::Send(cmd),
            Step::Expect(done),
            Step::Expect("> "),
        ],
    );
    QUIET_SECS.store(0, Ordering::Relaxed);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    out
}

pub(crate) fn soak(minutes: u64) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    host_server()?;
    // The release disk on the dev VM; `vbox_session` starts it again with the console attached.
    vbox_run(true, Some("headless"), false)?;
    vbox_quiet(&["controlvm", VM, "poweroff"]);
    while vm_info("VMState").is_some_and(|s| s != "poweroff" && s != "aborted") {
        thread::sleep(Duration::from_millis(200));
    }
    SESSION_SECS.store(minutes * 60 + 600, Ordering::Relaxed);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gui = {
        let stop = stop.clone();
        move || -> Result {
            let stop = stop.clone();
            thread::spawn(move || {
                let mut x = Instant::now().elapsed().as_nanos() as u64 | 1;
                let mut rand = move || {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x
                };
                while !stop.load(Ordering::Relaxed) {
                    let r = rand();
                    let (px, py) = (300 + (r % 1300) as i32, 100 + ((r >> 16) % 800) as i32);
                    let _ = vbox_mouse(px, py, 0, 0);
                    if r >> 40 & 3 == 0 {
                        let _ = vbox_mouse(px, py, 0, 1);
                        let _ = vbox_mouse(px, py, 0, 0);
                    }
                    if r >> 44 & 7 == 0 {
                        let _ = vbox(&["controlvm", VM, "keyboardputstring", "echo soak\n"]);
                    }
                    thread::sleep(Duration::from_millis(1500));
                }
            });
            Ok(())
        }
    };
    let gui: &dyn Fn() -> Result = &gui;
    let cmd = format!("soak {} 7\r", minutes * 60);
    let mut steps = vec![
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        pause(1000),
    ];
    // A Terminal only: System Info's "end process" button, clicked at random, ended processes
    // (the login shell once), which is what that button is for.
    steps.extend(open_app(Target::Vbox, 0));
    steps.extend([
        Step::Do(gui),
        Step::Send(&cmd),
        Step::Expect("SOAK: "),
        Step::Expect("> "),
        Step::Send("svc; echo SOAK_RAM; free\r"),
        Step::Expect("SOAK_RAM"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
    ]);
    let log = vbox_session("soak", None, &steps);
    stop.store(true, Ordering::Relaxed);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let log = log?;
    for l in log
        .lines()
        .filter(|l| l.starts_with("soak: "))
        .rev()
        .take(3)
    {
        println!("{}", l.trim_end());
    }
    if log.contains("SOAK: PASS") {
        println!("soak ({minutes} min): PASS");
        Ok(())
    } else {
        Err(format!("soak ({minutes} min): FAIL; see the log"))
    }
}

/// One server fuzzed alone on QEMU, as `bob`: `cargo xtask fuzz <server> [secs] [seed]
/// [trace-from]` (see `fuzz` in `apps/bench`); for chasing what `stress` found.
pub(crate) fn fuzz_one(server: &str, secs: u64, seed: u64, trace: Option<&str>) -> Result {
    let loader = build(Platform::Qemu, true, false)?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(secs + 120, Ordering::Relaxed);
    // the WebAssembly loader is fuzzed by /bin/wasm itself.
    let cmd = if server == "wasm" {
        format!("wasm --fuzz {secs} {seed}\r")
    } else {
        format!("fuzz {server} {secs} {seed} {}\r", trace.unwrap_or(""))
    };
    // USB pipes are root's only; every other server is fuzzed as bob.
    let (user, password, prompt) = match server {
        "usb" => ("root\r", "root-pw\r", "/root> "),
        _ => ("bob\r", "bob-pw\r", "/home/bob> "),
    };
    let result = boot(
        &format!("fuzz-{server}"),
        &loader,
        &[
            Step::Expect("login: "),
            Step::Send(user),
            Step::Expect("Password: "),
            Step::Send(user),
            Step::Expect("New password: "),
            Step::Send(password),
            Step::Expect("Retype new password: "),
            Step::Send(password),
            Step::Expect(prompt),
            Step::Send(&cmd),
            Step::Expect("FUZZ "),
            Step::Expect("> "),
        ],
    );
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = result?;
    let line = out.lines().find(|l| l.starts_with("FUZZ ")).unwrap_or("");
    println!("{}", line.trim_end());
    if line.contains("PASS") {
        Ok(())
    } else {
        Err(format!("fuzz {server}: FAIL"))
    }
}

/// sshd under fire from the host for `secs`: random bytes, a good banner then garbage,
/// a good banner and a mangled KEXINIT; a real login every 30 s must work, and sshd must never
/// end (svcmgr would say so on the console).
pub(crate) fn fuzz_ssh(secs: u64) -> Result {
    let loader = build(Platform::Qemu, true, true)?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(secs + 300, Ordering::Relaxed);
    let run: &'static dyn Fn() -> Result = Box::leak(Box::new(move || {
        use std::io::{Read, Write};
        let start = Instant::now();
        let (mut seed, mut conns, mut logins) = (0x5e05_5eed_u64, 0u64, 0u64);
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut last_login = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) {
            if let Ok(mut s) = std::net::TcpStream::connect("127.0.0.1:2222") {
                let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                let kind = rand() % 3;
                if kind > 0 {
                    let _ = s.write_all(b"SSH-2.0-OpenSSH_9.9\r\n");
                }
                let mut junk = vec![0u8; (rand() % 4000) as usize + 1];
                for b in junk.iter_mut() {
                    *b = rand() as u8;
                }
                if kind == 2 && junk.len() > 6 {
                    // A packet header: length, padding, SSH_MSG_KEXINIT (20); the rest random.
                    let len = (junk.len() - 4) as u32;
                    junk[..4].copy_from_slice(&len.to_be_bytes());
                    junk[5] = 20;
                }
                let _ = s.write_all(&junk);
                let _ = s.read(&mut [0u8; 512]);
                conns += 1;
            }
            // About 2 a second: faster, closed connections hold net's 52 TCP buffers (TIME-WAIT)
            // and new ones are refused until they free (a limit noted in the earlier report).
            std::thread::sleep(Duration::from_millis(300));
            if last_login.elapsed() > Duration::from_secs(30) {
                // Three tries, 5 s apart: a busy moment may refuse one connection.
                let mut last = String::new();
                let ok = (0..3).any(|i| {
                    if i > 0 {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                    match ssh_run(&["root@127.0.0.1", "echo fuzz-alive"], &[], None) {
                        Ok((0, out)) if out.contains("fuzz-alive") => true,
                        Ok((code, out)) => {
                            last = format!("{code}: {out:?}");
                            false
                        }
                        Err(e) => {
                            last = e;
                            false
                        }
                    }
                });
                if !ok {
                    return Err(format!("login during the fuzz failed 3 times ({last})"));
                }
                logins += 1;
                last_login = Instant::now();
            }
        }
        println!("fuzz-ssh: {conns} garbage connections, {logins} logins in {secs} s");
        Ok(())
    }));
    let result = boot(
        "fuzz-ssh",
        &loader,
        &[
            Step::Expect("login: "),
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root\r"),
            Step::Expect("New password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Retype new password: "),
            Step::Send("root-pw\r"),
            Step::Expect("/root> "),
            ssh_authorize_step(),
            Step::Expect("keys-set"),
            Step::Do(run),
            Step::Send("svc list\r"),
            Step::Expect("sshd       daemon"),
            Step::Expect("> "),
        ],
    );
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = result?;
    if out.contains("svcmgr: sshd ended") {
        return Err("fuzz-ssh: FAIL (sshd ended during the fuzz)".into());
    }
    println!("FUZZ sshd: PASS");
    Ok(())
}
