//! Booting a machine and driving its console through steps; capturing a hang.

use super::*;

pub(crate) fn boot(log: &str, loader: &Path, steps: &[Step]) -> Result<String> {
    boot_with(log, qemu_test(loader), steps)
}

/// Runs `steps` on the console of the QEMU `cmd` starts (with the test harness's I/O added).
pub(crate) fn boot_with(log: &str, cmd: Command, steps: &[Step]) -> Result<String> {
    let mut child = test_io(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let result = drive(log, stdout, &mut stdin, steps, &mut || Ok(()));
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Runs `steps` against a serial console (QEMU's stdio, VirtualBox's TCP serial port): waits for
/// each expected string in order, sends input. `alive` is polled every second while waiting, to
/// fail fast when the machine stops. Returns everything printed, and saves it, pass or fail, to
/// `log_dir()/<log>.log`.
/// While a session runs: whether the Mac itself reaches https://example.com, every 5 s, with
/// the UTC time, into `<log>-host-net.log`. Steps that go out (example.com, 8.8.8.8, NTP)
/// failed while the Mac's own network was down for a minute (curl alongside showed
/// the same seconds); a check after the session came too late to show it.
/// What `host_probe` saw: whether the Mac is online now, and when it last was not (Unix s).
#[derive(Default)]
pub(crate) struct Probe {
    pub(crate) stop: std::sync::atomic::AtomicBool,
    pub(crate) online: std::sync::atomic::AtomicBool,
    pub(crate) down_at: std::sync::atomic::AtomicU64,
}

pub(crate) fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn host_probe(log: &str) -> std::sync::Arc<Probe> {
    let probe = std::sync::Arc::new(Probe::default());
    probe.online.store(true, Ordering::Relaxed);
    let (state, path) = (probe.clone(), log_dir().join(format!("{log}-host-net.log")));
    thread::spawn(move || {
        while !state.stop.load(Ordering::Relaxed) {
            let secs = unix_secs();
            let out = Command::new("curl")
                .args(["-s", "-o", "/dev/null", "-m", "4"])
                .args([
                    "-w",
                    "%{http_code} connect %{time_connect}s",
                    "https://example.com",
                ])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let ok = out.starts_with("200");
            state.online.store(ok, Ordering::Relaxed);
            if !ok {
                state.down_at.store(secs, Ordering::Relaxed);
            }
            let line = format!(
                "{:02}:{:02}:{:02} UTC {out}\n",
                secs / 3600 % 24,
                secs / 60 % 60,
                secs % 60
            );
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(line.as_bytes());
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
    probe
}

pub(crate) fn drive(
    log: &str,
    mut console: impl Read + Send + 'static,
    input: &mut impl Write,
    steps: &[Step],
    alive: &mut dyn FnMut() -> Result,
) -> Result<String> {
    let probe = host_probe(log);
    let (tx, rx) = mpsc::channel();
    // the console as it comes, each line with the host's UTC time: a long run can be
    // followed, and a hang placed in time (`<log>.log` is written only at the end).
    let live = log_dir().join(format!("{log}-live.log"));
    thread::spawn(move || {
        let mut file = fs::create_dir_all(log_dir())
            .and_then(|()| fs::File::create(&live))
            .ok();
        let mut line_start = true;
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = console.read(&mut buf) {
            if let Some(f) = file.as_mut() {
                let mut stamped = Vec::with_capacity(n + 64);
                for &b in &buf[..n] {
                    if line_start {
                        let t = unix_secs() % 86400;
                        let at = format!("{:02}:{:02}:{:02} ", t / 3600, t / 60 % 60, t % 60);
                        stamped.extend_from_slice(at.as_bytes());
                    }
                    stamped.push(b);
                    line_start = b == b'\n';
                }
                let _ = f.write_all(&stamped);
            }
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    // Read at every check: a step may lengthen the session (`chaos` once it is logged in).
    let started = Instant::now();
    // Under TCG the whole session runs several times slower (`tcg_factor`).
    let deadline =
        || started + Duration::from_secs(SESSION_SECS.load(Ordering::Relaxed) * tcg_factor());
    let (mut out, mut cursor) = (String::new(), 0);
    // Bytes of a UTF-8 character cut between two reads, kept for the next one.
    let mut partial: Vec<u8> = Vec::new();
    let mut take = |out: &mut String, chunk: Vec<u8>| {
        partial.extend(chunk);
        let valid = match std::str::from_utf8(&partial) {
            Ok(_) => partial.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => partial.len(),
        };
        out.push_str(&String::from_utf8_lossy(&partial[..valid]));
        partial.drain(..valid);
    };
    let mut result = Ok(());
    'steps: for step in steps {
        match step {
            Step::Send(text) => {
                if let Err(e) = input
                    .write_all(text.as_bytes())
                    .and_then(|()| input.flush())
                {
                    result = Err(format!("writing to the console: {e}"));
                    break;
                }
            }
            Step::Do(action) => {
                if let Err(e) = action() {
                    result = Err(e);
                    break;
                }
            }
            Step::Off => loop {
                let left = deadline().saturating_duration_since(Instant::now());
                if left.is_zero() {
                    result = Err("timed out waiting for the machine to power off".into());
                    break 'steps;
                }
                match rx.recv_timeout(left.min(Duration::from_secs(1))) {
                    Ok(chunk) => take(&mut out, chunk),
                    Err(mpsc::RecvTimeoutError::Timeout) if alive().is_ok() => {}
                    Err(_) => break,
                }
            },
            Step::Online(send, want) => {
                let mut tries = 0;
                'attempt: loop {
                    tries += 1;
                    let started = unix_secs();
                    if let Err(e) = input
                        .write_all(send.as_bytes())
                        .and_then(|()| input.flush())
                    {
                        result = Err(format!("writing to the console: {e}"));
                        break 'steps;
                    }
                    let give_up = Instant::now() + Duration::from_secs(60);
                    loop {
                        if let Some(pos) = out[cursor..].find(want) {
                            cursor += pos + want.len();
                            break 'attempt;
                        }
                        let now = Instant::now();
                        if now >= deadline() {
                            result = Err(format!("timed out waiting for {want:?}"));
                            break 'steps;
                        }
                        if now >= give_up {
                            let mac_down = probe.down_at.load(Ordering::Relaxed) >= started;
                            if !mac_down || tries == 3 {
                                result = Err(format!(
                                    "no {want:?} within a minute ({})",
                                    if mac_down {
                                        "the Mac was offline at each of 3 tries"
                                    } else {
                                        "the Mac stayed online"
                                    }
                                ));
                                break 'steps;
                            }
                            out.push_str("\n[xtask: the Mac was offline; trying again]\n");
                            let back = Instant::now() + Duration::from_secs(180);
                            while !probe.online.load(Ordering::Relaxed) && Instant::now() < back {
                                thread::sleep(Duration::from_secs(1));
                            }
                            continue 'attempt;
                        }
                        if let Ok(chunk) = rx.recv_timeout(Duration::from_secs(1)) {
                            take(&mut out, chunk);
                        }
                    }
                }
            }
            Step::Poll(send, want) => {
                let give_up = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Err(e) = input
                        .write_all(send.as_bytes())
                        .and_then(|()| input.flush())
                    {
                        result = Err(format!("writing to the console: {e}"));
                        break 'steps;
                    }
                    let next = Instant::now() + Duration::from_millis(250);
                    while Instant::now() < next {
                        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                            take(&mut out, chunk);
                        }
                    }
                    if let Some(pos) = out[cursor..].find(want) {
                        cursor += pos + want.len();
                        break;
                    }
                    if Instant::now() >= give_up.min(deadline()) {
                        result = Err(format!("no {want:?} within 5 s of sending {send:?}"));
                        break 'steps;
                    }
                }
            }
            Step::Echo(text, limit) => {
                // What came already is not an echo.
                while let Ok(chunk) = rx.try_recv() {
                    take(&mut out, chunk);
                }
                cursor = out.len();
                let mut worst = Duration::ZERO;
                for c in text.chars() {
                    let t0 = Instant::now();
                    let mut key = [0u8; 4];
                    if let Err(e) = input
                        .write_all(c.encode_utf8(&mut key).as_bytes())
                        .and_then(|()| input.flush())
                    {
                        result = Err(format!("writing to the console: {e}"));
                        break 'steps;
                    }
                    while !out[cursor..].contains(c) {
                        match rx.recv_timeout(Duration::from_secs(5)) {
                            Ok(chunk) => take(&mut out, chunk),
                            Err(_) => {
                                result = Err(format!("key {c:?} not echoed within 5 s"));
                                break 'steps;
                            }
                        }
                    }
                    worst = worst.max(t0.elapsed());
                    cursor = out.len();
                }
                let us = worst.as_micros() as u64;
                let limit = limit * tcg_factor();
                out.push_str(&format!(
                    "\n[xtask] METRIC key_echo_us={us} (limit {limit})\n"
                ));
                if us > limit {
                    result = Err(format!("a key took {us} µs to be echoed (limit {limit})"));
                    break 'steps;
                }
            }
            Step::PingMedian(limit) => {
                const LINE: &str = "round trip min/avg/max = ";
                let start = cursor;
                let end = loop {
                    if let Some(pos) = out[cursor..].find(LINE) {
                        break cursor + pos;
                    }
                    match rx.recv_timeout(Duration::from_secs(30)) {
                        Ok(chunk) => take(&mut out, chunk),
                        Err(_) => {
                            result = Err("no ping summary within 30 s".into());
                            break 'steps;
                        }
                    }
                };
                cursor = end + LINE.len();
                let mut times = ping_times(&out[start..end]);
                times.sort_unstable();
                let (Some(&median), Some(&slowest)) = (times.get(times.len() / 2), times.last())
                else {
                    result = Err("ping: no reply".into());
                    break 'steps;
                };
                println!(
                    "[xtask] METRIC ping_busy_median_us={median} (slowest {slowest} µs of {} replies)",
                    times.len()
                );
                let limit = limit * tcg_factor();
                if median > limit {
                    result = Err(format!(
                        "ping's median reply took {median} µs (limit {limit}; slowest {slowest} µs)"
                    ));
                    break 'steps;
                }
            }
            Step::Expect(want) => {
                let mut heard = Instant::now();
                loop {
                    if let Some(pos) = out[cursor..].find(want) {
                        cursor += pos + want.len();
                        break;
                    }
                    // Only new text can hold a match from now on: keep the search linear when a
                    // program floods the console (the `ui` fuzzer).
                    let mut from = out.len().saturating_sub(want.len()).max(cursor);
                    while !out.is_char_boundary(from) {
                        from -= 1;
                    }
                    cursor = from;
                    let left = deadline().saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        result = Err(format!(
                            "timed out waiting for {want:?} (the session's {} s limit)",
                            SESSION_SECS.load(Ordering::Relaxed) * tcg_factor()
                        ));
                        break 'steps;
                    }
                    match rx.recv_timeout(left.min(Duration::from_secs(1))) {
                        Ok(chunk) => {
                            heard = Instant::now();
                            take(&mut out, chunk)
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Err(e) = alive() {
                                result = Err(e);
                                break 'steps;
                            }
                            let quiet = QUIET_SECS.load(Ordering::Relaxed);
                            if quiet > 0 && heard.elapsed().as_secs() >= quiet {
                                let console = out.clone();
                                let mut seen =
                                    hang_capture(log, &console, &rx, &mut |c| take(&mut out, c));
                                // From outside the stuck console: every process, then fs and net alone.
                                for c in ["ps", "ls /tmp", "ping -c 1 10.0.2.2"] {
                                    let o = ssh_run(&["root@127.0.0.1", c], &[], Some("root-pw"))
                                        .map_or_else(|e| e, |(_, o)| o);
                                    seen.push_str(&format!("$ {c}\n{o}\n"));
                                }
                                // Kill the stuck programs (not the session's own): what the waiting one
                                // then prints names the step that hung.
                                let session =
                                    ["ps", "shell", "session", "sshd", "httpd", "soak", "login"];
                                for line in seen.clone().lines() {
                                    let f: Vec<&str> = line.split_whitespace().collect();
                                    if let [pid, "running", _, _, name] = f[..]
                                        && !session.contains(&name)
                                    {
                                        let c = format!("kill {pid}");
                                        let o =
                                            ssh_run(&["root@127.0.0.1", &c], &[], Some("root-pw"))
                                                .map_or_else(|e| e, |(_, o)| o);
                                        seen.push_str(&format!("$ {c} ({name})\n{o}\n"));
                                    }
                                }
                                let until = Instant::now() + Duration::from_secs(30);
                                while let Ok(chunk) =
                                    rx.recv_timeout(until.saturating_duration_since(Instant::now()))
                                {
                                    take(&mut out, chunk);
                                }
                                result = Err(format!(
                                    "the console was silent for {quiet} s while waiting for {want:?}; over ssh:\n{seen}"
                                ));
                                break 'steps;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            result = Err(format!("console closed while waiting for {want:?}"));
                            break 'steps;
                        }
                    }
                }
            }
        }
    }
    let path = log_dir().join(format!("{log}.log"));
    let mut text = out.clone();
    probe.stop.store(true, Ordering::Relaxed);
    let result =
        result.map_err(|e| format!("{e} (the Mac's own network, every 5 s: {log}-host-net.log)"));
    if let Err(e) = &result {
        text.push_str(&format!("\n--- FAILED: {e}\n"));
    }
    if let Err(e) = fs::create_dir_all(log_dir()).and_then(|()| fs::write(&path, text)) {
        eprintln!("xtask: cannot save {}: {e}", path.display());
    }
    match result {
        Ok(()) => Ok(out),
        Err(e) => Err(format!(
            "{}\nfull log: {}",
            with_tail(e, &out),
            path.display()
        )),
    }
}

/// a silent console, seen first without touching the guest. `sample` shows where
/// QEMU's threads are (a vCPU thread asleep in its WFI wait while a guest deadline has passed
/// is a missed timer interrupt); its full output goes to `<log>-qemu-sample.txt`. Then the
/// monitor reads the vCPU's registers, which takes the vCPU out of its wait: whether the
/// console moves in the next 10 s says if that alone freed the guest. Only then ssh (its
/// packets are interrupts, which freed every hang so far).
pub(crate) fn hang_capture(
    log: &str,
    console: &str,
    rx: &mpsc::Receiver<Vec<u8>>,
    take: &mut dyn FnMut(Vec<u8>),
) -> String {
    let mut seen = black_box(log, console);
    let pid = Command::new("pgrep")
        .args(["-n", "qemu-system-aarch64"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match pid {
        Some(pid) => {
            let file = log_dir().join(format!("{log}-qemu-sample.txt"));
            // The system one: a Python package may put its own `sample` first on PATH.
            let r = Command::new("/usr/bin/sample")
                .args([pid.as_str(), "3", "-file"])
                .arg(&file)
                .output();
            let text = fs::read_to_string(&file).unwrap_or_default();
            // Where the vCPU thread was. QEMU 11.1 lets Hypervisor.framework wait out a WFI
            // (`Hv::Vcpu::run` -> `wait_for_interrupt`; a sample of an idle guest);
            // older QEMUs wait in `hvf_wfi`.
            let found: Vec<&str> = [
                "Hv::Vcpu::run",
                "wait_for_interrupt",
                "hvf_wfi",
                "hvf_wait_for_ipi",
            ]
            .into_iter()
            .filter(|f| text.contains(f))
            .collect();
            seen.push_str(&format!(
                "$ sample {pid} 3 ({}): frames seen: {found:?}; full: {}\n",
                r.map_or_else(|e| e.to_string(), |o| o.status.to_string()),
                file.display()
            ));
        }
        None => seen.push_str("no qemu-system-aarch64 to sample\n"),
    }
    // The monitor echoes each typed key with cursor moves: keep its answer only.
    let regs = qemu_monitor_text("info registers")
        .unwrap_or_else(|e| e)
        .lines()
        .filter(|l| !l.contains('\x1b') && !l.starts_with("(qemu)"))
        .collect::<Vec<_>>()
        .join("\n");
    seen.push_str(&format!("$ (monitor) info registers\n{regs}\n"));
    // A guest that loops: where, over 2 s (PC and LR; EL0t is a program, EL1h the kernel).
    let mut where_ = String::new();
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(200));
        let r = qemu_monitor_text("info registers").unwrap_or_default();
        let field = |k: &str| {
            r.split_whitespace()
                .find_map(|w| w.strip_prefix(k))
                .unwrap_or("?")
                .to_string()
        };
        let el = if r.contains("EL0t") { "EL0" } else { "EL1" };
        where_.push_str(&format!(" {el} pc {} lr {}\n", field("PC="), field("X30=")));
    }
    seen.push_str(&format!("$ (monitor) 10 samples, 200 ms apart:\n{where_}"));
    // The console's UART (QEMU virt: PL011 at 0x9000000, SPI 1 = INTID 33) and its line in
    // the GIC distributor: a TX interrupt that never comes stalls `ui`'s output. Reading these
    // registers changes nothing (not the data register).
    let mut uart = String::new();
    for (name, addr) in [
        ("UARTFR", 0x0900_0018u64),
        ("UARTCR", 0x0900_0030),
        ("UARTIMSC", 0x0900_0038),
        ("UARTRIS", 0x0900_003c),
        ("UARTMIS", 0x0900_0040),
        ("GICD_ISENABLER1", 0x0800_0104),
        ("GICD_ISPENDR1", 0x0800_0204),
        ("GICD_ISACTIVER1", 0x0800_0304),
    ] {
        let v = qemu_monitor_text(&format!("xp /1wx {addr:#x}")).unwrap_or_else(|e| e);
        let v = v
            .lines()
            .find(|l| l.contains(": 0x"))
            .unwrap_or("?")
            .trim()
            .to_string();
        uart.push_str(&format!(" {name} {v}\n"));
    }
    seen.push_str(&format!(
        "$ (monitor) the console's UART and its interrupt (bit 1 = INTID 33):\n{uart}"
    ));
    let until = Instant::now() + Duration::from_secs(10);
    let mut moved = 0;
    while let Ok(chunk) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        moved += chunk.len();
        take(chunk);
    }
    seen.push_str(&format!(
        "console after the monitor's read, 10 s: {moved} bytes{}\n",
        if moved > 0 {
            " (the read freed the guest)"
        } else {
            ""
        }
    ));
    seen
}

/// Reads guest physical memory through the monitor: `n` 64-bit words from `at`.
pub(crate) fn guest_words(at: u64, n: usize) -> Vec<u64> {
    let text = qemu_monitor_text(&format!("xp /{n}gx {at:#x}")).unwrap_or_default();
    text.lines()
        .filter_map(|l| l.split_once(": "))
        .flat_map(|(_, v)| v.split_whitespace())
        .filter_map(|w| u64::from_str_radix(w.trim_start_matches("0x"), 16).ok())
        .take(n)
        .collect()
}

/// `init`'s black box (`abi::DevPage::black_box`, its address logged at boot): every
/// process's TCB object, as the kernel keeps it (saved registers, thread state, scheduling
/// context), into `<log>-tcbs.txt`. Read while the guest is stuck, before anything wakes it.
pub(crate) fn black_box(log: &str, console: &str) -> String {
    let Some(at) = console.lines().rev().find_map(|l| {
        let rest = l.split("black box at paddr 0x").nth(1)?;
        u64::from_str_radix(rest.split_whitespace().next()?, 16).ok()
    }) else {
        return "no black box address in the console\n".into();
    };
    // `ended` and `ended_next` follow the slots (abi::DevPage).
    let words = guest_words(at, 64 * 3 + 16 * 3 + 1);
    let (slots, rest) = words.split_at(words.len().min(64 * 3));
    let mut ended = String::new();
    if rest.len() == 16 * 3 + 1 {
        let next = rest[48] as usize;
        for k in (0..16.min(next)).rev() {
            let e = &rest[((next - 1 - k) % 16) * 3..][..3];
            let name = String::from_utf8_lossy(&e[0].to_le_bytes())
                .trim_end_matches('\0')
                .to_string();
            ended.push_str(&format!(" {name}({}) {}", e[1], e[2] as i64));
        }
    }
    let words = slots;
    let mut dump = String::new();
    let mut names = Vec::new();
    for (i, slot) in words.chunks(3).enumerate() {
        let [name, pid, tcb] = slot else { continue };
        if *tcb == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&name.to_le_bytes())
            .trim_end_matches('\0')
            .to_string();
        names.push(format!("{name}({pid})"));
        // The TCB object: its CNode slots, then `tcb_t` (seL4's TCB_OFFSET, 1 KiB on aarch64).
        let t = guest_words(tcb + 1024, 128);
        dump.push_str(&format!("slot {i} {name} pid {pid} tcb {tcb:#x}\n"));
        for (k, w) in t.chunks(4).enumerate() {
            let row: Vec<String> = w.iter().map(|x| format!("{x:016x}")).collect();
            dump.push_str(&format!("  +{:03x}: {}\n", k * 32, row.join(" ")));
        }
    }
    let file = log_dir().join(format!("{log}-tcbs.txt"));
    let _ = fs::write(&file, dump);
    format!(
        "black box at {at:#x}: {} processes ({}); TCBs in {}\nlast ended, oldest first:{ended}\n",
        names.len(),
        names.join(" "),
        file.display()
    )
}
