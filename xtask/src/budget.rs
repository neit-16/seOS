//! `check`, `budget` and `bench`: lints, sizes, RAM, speed.

use super::*;

pub(crate) fn check() -> Result {
    build_libsel4()?; // libsel4 headers are needed to type-check the OS crates
    sh(cargo().args(["fmt", "--all", "--check"]))?;
    sh(cargo().args(["clippy", "--", "-D", "warnings"]))?; // host crates (default-members)
    build_apps()?;
    sh(cargo_app("clippy").args(["--", "-D", "warnings"]))?;
    sh(cargo_sel4("clippy").args(["--", "-D", "warnings"]))?;
    sh(cargo().arg("test"))?;
    // ADR-39: Kani proves init's admission of program memory (`resource::admit`);
    // ADR-51: and dmaguard's checks (`dmacheck`).
    if Command::new("cargo-kani").arg("--version").output().is_ok() {
        sh(cargo().args(["kani", "-p", "resource"]))?;
        sh(cargo().args(["kani", "-p", "dmacheck"]))
    } else {
        println!(
            "WARNING: Kani is not installed: `resource::admit` and `dmacheck` NOT proven (cargo install --locked kani-verifier && cargo kani setup)"
        );
        Ok(())
    }
}

/// the headless build, idle with `sshd` running and root's shell logged in: RAM
/// used (`free`), and when `sshd` listened (its log: counter time since the machine started,
/// less init's self-tests, which a normal build does not run).
pub(crate) fn headless_metrics() -> Result<(u64, u64)> {
    HEADLESS.store(true, Ordering::Relaxed);
    let out = build(Platform::Qemu, true, true).and_then(|loader| {
        disk_image(&qemu_disk(), None)?;
        boot(
            "budget-headless",
            &loader,
            &[
                Step::Expect("INIT READY"),
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect(": "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send("sleep 2; free; cat /var/log/sshd.log\r"),
                Step::Expect(" ms after start)"),
                Step::Expect("> "),
            ],
        )
    });
    HEADLESS.store(false, Ordering::Relaxed);
    let out = out?;
    let used_kib: u64 = out
        .split("total         used")
        .nth(1)
        .and_then(|r| r.lines().nth(1))
        .and_then(|l| l.split_whitespace().nth(2))
        .and_then(|n| n.parse().ok())
        .ok_or("headless: no `free` output")?;
    let ready_ms: u64 = out
        .split(" ms after start)")
        .next()
        .and_then(|r| r.rsplit('(').next())
        .and_then(|n| n.trim().parse().ok())
        .ok_or("headless: no sshd listening line")?;
    let tests = metrics(&out)
        .into_iter()
        .find(|(k, _)| k == "selftest_us")
        .map_or(0, |(_, v)| v);
    Ok((used_kib << 10, (ready_ms * 1000).saturating_sub(tests)))
}

pub(crate) fn budget(save: bool) -> Result {
    let loader = build(Platform::Qemu, true, true)?;
    disk_image(&qemu_disk(), None)?;
    let out = boot("budget", &loader, &[Step::Expect("INIT READY")])?;
    let metrics = metrics(&out);
    let metric = |name: &str| {
        metrics
            .iter()
            .find(|(k, _)| k == name)
            .map(|&(_, v)| v)
            .ok_or_else(|| format!("init did not report {name}"))
    };
    let free = metric("ram_free_bytes")?;
    let size = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.len())
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    // The root task embeds the servers (and, in this self-test build, `demo`).
    let embedded: u64 = [
        "ui", "fs", "devices", "nic", "blk", "usb", "dmaguard", "sysinit", "demo",
    ]
    .iter()
    .map(|a| size(&app_elf(a)))
    .sum::<Result<u64>>()?;
    let mut values = vec![
        (
            "init_bytes",
            size(&root().join("target/qemu/rootserver.elf"))?.saturating_sub(embedded),
        ),
        ("ui_bytes", size(&app_elf("ui"))?),
        ("fs_bytes", size(&app_elf("fs"))?),
        ("devices_bytes", size(&app_elf("devices"))?),
        ("usb_bytes", size(&app_elf("usb"))?),
        ("dmaguard_bytes", size(&app_elf("dmaguard"))?),
        // The elfloader image carries kernel, DTB and init.
        ("image_bytes", size(&loader)?),
        (
            "ram_used_bytes",
            ((QEMU_MEM_MIB as u64) << 20).saturating_sub(free),
        ),
        ("init_ram_bytes", metric("init_ram_bytes")?),
        ("shell_bytes", size(&app_elf("shell"))?),
        ("core_bytes", size(&app_elf("coreutils"))?),
        ("fetch_bytes", size(&app_elf("fetch"))?),
        ("httpd_bytes", size(&app_elf("httpd"))?),
        ("sshd_bytes", size(&app_elf("sshd"))?),
        ("aot_bytes", size(&app_elf("aot"))?),
        (
            "bin_bytes",
            dir_size(&root().join("target/qemu/rootfs/bin"))?,
        ),
        // M1: the system on the disk (everything in the system partition's tree), but what
        // only tests use (not on release disks; nor the modules compiled
        // and signed with the development key).
        (
            "system_disk_bytes",
            tree_size(&root().join("target/qemu/rootfs"))?
                .saturating_sub(
                    tree_size(
                        &root()
                            .join("target/qemu/rootfs")
                            .join(wasi::GUEST_DIR.trim_start_matches('/')),
                    )
                    .unwrap_or(0),
                )
                .saturating_sub(aot_files_size(
                    &root().join("target/qemu/rootfs/usr/share/wasm"),
                )),
        ),
        ("rust_loc", rust_loc(&root())?),
        ("root_task_loc", root_task_loc(&root())),
        ("tcb_loc", tcb_loc(&root())),
        ("deps", deps(&root())?),
    ];
    let (ram, ready) = headless_metrics()?;
    values.push(("ram_headless_bytes", ram));
    values.push(("sshd_ready_us", ready));

    let baseline = fs::read_to_string(root().join("budget.json")).unwrap_or_default();
    let mut over = Vec::new();
    println!(
        "{:<16} {:>12} {:>12} {:>9}",
        "metric", "value", "budget", "vs base"
    );
    for &(name, value) in &values {
        let limit = BUDGETS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|&(_, l)| l)
            .unwrap();
        let change = json_get(&baseline, name)
            .filter(|&b| b > 0)
            .map(|b| (value as f64 / b as f64 - 1.0) * 100.0);
        let shown = change
            .map(|c| format!("{c:+.1}%"))
            .unwrap_or_else(|| "-".into());
        let over_limit = limit > 0 && value > limit;
        let flag = if over_limit {
            "  OVER BUDGET"
        } else if change.is_some_and(|c| c > 5.0) {
            "  >5%: explain in report"
        } else {
            ""
        };
        let limit = if limit > 0 {
            limit.to_string()
        } else {
            "-".into()
        };
        println!("{name:<16} {value:>12} {limit:>12} {shown:>9}{flag}");
        if over_limit {
            over.push(name);
        }
    }
    let json = to_json(&values);
    fs::write(root().join("target/budget.json"), &json).map_err(|e| e.to_string())?;
    if save {
        fs::write(root().join("budget.json"), &json).map_err(|e| e.to_string())?;
        println!("saved budget.json as the new baseline");
    }
    if over.is_empty() {
        Ok(())
    } else {
        Err(format!("over budget: {}", over.join(", ")))
    }
}

/// Total size of the files in `dir`.
/// Bytes of the files under `dir`, subdirectories included.
/// The `.aot` files under `dir` (test disks only, ADR-42).
pub(crate) fn aot_files_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => aot_files_size(&e.path()),
            Ok(t) if t.is_file() && e.path().extension().is_some_and(|x| x == "aot") => {
                e.metadata().map_or(0, |m| m.len())
            }
            _ => 0,
        })
        .sum()
}

pub(crate) fn tree_size(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for e in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let e = e.map_err(|e| e.to_string())?;
        let m = e.metadata().map_err(|e| e.to_string())?;
        total += if m.is_dir() {
            tree_size(&e.path())?
        } else {
            m.len()
        };
    }
    Ok(total)
}

pub(crate) fn dir_size(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for e in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        total += e
            .and_then(|e| e.metadata())
            .map_err(|e| e.to_string())?
            .len();
    }
    Ok(total)
}

/// Non-blank, non-comment lines of our own Rust code (xtask excluded).
/// Lines of code in `text`: not blank, not comments; with `skip_selftest`, without the items
/// under `#[cfg(feature = "selftest")]` (test builds only).
pub(crate) fn code_lines(text: &str, skip_selftest: bool) -> u64 {
    let mut n = 0;
    let mut lines = text.lines().map(str::trim);
    while let Some(l) = lines.next() {
        if skip_selftest && l.starts_with("#[cfg(feature = \"selftest\")]") {
            // The item after it: to its closing brace (or its `;`).
            let mut depth = 0i64;
            for l in lines.by_ref() {
                depth += l.matches('{').count() as i64 - l.matches('}').count() as i64;
                if depth <= 0 && (l.ends_with('}') || l.ends_with(';') || l.ends_with("},")) {
                    break;
                }
            }
            continue;
        }
        if !l.is_empty() && !l.starts_with("//") {
            n += 1;
        }
    }
    n
}

/// the root task's code in a normal build (`init` without its self-tests).
pub(crate) fn root_task_loc(root: &Path) -> u64 {
    fs::read_dir(root.join("servers/init/src"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "rs")
                && !p
                    .file_name()
                    .is_some_and(|n| n == "selftest.rs" || n == "proctest.rs")
        })
        .map(|p| code_lines(&fs::read_to_string(&p).unwrap_or_default(), true))
        .sum()
}

/// the trusted computing base's code: the kernel as built (the pruned C file the
/// build compiles), the root task, and the device drivers (`drivers/`).
pub(crate) fn tcb_loc(root: &Path) -> u64 {
    let kernel = fs::read_to_string(root.join("target/qemu/boot/kernel/kernel_all_pp_prune.c"))
        .map_or(0, |t| code_lines(&t, false));
    let mut drivers = 0;
    for entry in fs::read_dir(root.join("drivers"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for f in fs::read_dir(entry.path().join("src"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if f.path().extension().is_some_and(|e| e == "rs") {
                drivers += code_lines(&fs::read_to_string(f.path()).unwrap_or_default(), false);
            }
        }
    }
    let root_task = root_task_loc(root);
    println!("tcb: kernel {kernel}, root task {root_task}, drivers {drivers} lines");
    kernel + root_task + drivers
}

pub(crate) fn rust_loc(root: &Path) -> Result<u64> {
    fn walk(dir: &Path, total: &mut u64) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, total);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = fs::read_to_string(&path).unwrap_or_default();
                *total += text
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with("//"))
                    .count() as u64;
            }
        }
    }
    let mut total = 0;
    for dir in ["servers", "crates", "drivers", "apps"] {
        walk(&root.join(dir), &mut total);
    }
    Ok(total)
}

/// Counts third-party `[workspace.dependencies]` (our own `path =` crates are not counted);
/// every dependency must be declared there and in docs/deps.md.
pub(crate) fn deps(root: &Path) -> Result<u64> {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).map_err(|e| e.to_string())?;
    let names: Vec<&str> = section(&manifest, "[workspace.dependencies]")
        .filter(|l| !l.contains("path ="))
        .filter_map(|l| l.split_once('=').map(|(k, _)| k.trim()))
        .collect();
    let doc = fs::read_to_string(root.join("docs/deps.md")).unwrap_or_default();
    let undocumented: Vec<&&str> = names
        .iter()
        .filter(|n| !doc.contains(&format!("`{n}`")))
        .collect();
    if !undocumented.is_empty() {
        return Err(format!(
            "dependencies missing from docs/deps.md: {undocumented:?}"
        ));
    }
    for member in ["servers", "crates", "drivers", "apps", "xtask"] {
        for manifest in manifests(&root.join(member)) {
            let text = fs::read_to_string(&manifest).unwrap_or_default();
            if let Some(line) = section(&text, "[dependencies]")
                .find(|l| l.contains('=') && !l.contains("workspace"))
            {
                return Err(format!(
                    "{}: `{line}` must use a [workspace.dependencies] entry",
                    manifest.display()
                ));
            }
        }
    }
    Ok(names.len() as u64)
}

pub(crate) fn section<'a>(text: &'a str, header: &str) -> impl Iterator<Item = &'a str> {
    text.lines()
        .map(str::trim)
        .skip_while(move |l| *l != header)
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

pub(crate) fn manifests(dir: &Path) -> Vec<PathBuf> {
    let direct = dir.join("Cargo.toml");
    if direct.exists() {
        return vec![direct];
    }
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| manifests(&e.path()))
        .collect()
}

pub(crate) fn to_json(values: &[(&str, u64)]) -> String {
    let body: Vec<String> = values
        .iter()
        .map(|(k, v)| format!("  \"{k}\": {v}"))
        .collect();
    format!("{{\n{}\n}}\n", body.join(",\n"))
}

pub(crate) fn json_get(json: &str, key: &str) -> Option<u64> {
    let rest = &json[json.find(&format!("\"{key}\""))? + key.len() + 2..];
    rest.trim_start_matches([':', ' '])
        .split([',', '\n', '}'])
        .next()?
        .trim()
        .parse()
        .ok()
}

/// timing limits of the test steps (a key's echo, ping) are times this under TCG
/// (`--assured`, `--tcg`): the CPU is emulated, several times slower; what they check still runs.
pub(crate) fn tcg_factor() -> u64 {
    if accel().is_none() { 10 } else { 1 }
}

pub(crate) fn bench(runs: usize, save: bool) -> Result {
    if accel().is_none() {
        println!(
            "WARNING: no HVF/KVM (QEMU TCG emulation): timings are NOT valid and are not compared to budgets."
        );
    }
    let loader = build(Platform::Qemu, true, true)?;
    tls_server()?;
    // a busy host voids the timings (the earlier ran at load 4-5.5); said, not refused.
    let load = Command::new("sysctl").args(["-n", "vm.loadavg"]).output();
    if let Some(one) = load.ok().and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .nth(1)
            .and_then(|l| l.parse::<f64>().ok())
    }) && one > 2.0
    {
        println!(
            "WARNING: the host's load is {one:.1} (1 min): timings may be slow; run bench on a quiet Mac."
        );
    }
    // the CPU benchmarks on wasmi add about a minute to each boot.
    SESSION_SECS.store(300, Ordering::Relaxed);
    let mut samples: Vec<(String, Vec<u64>)> = Vec::new();
    for i in 1..=runs {
        disk_image(&qemu_disk(), None)?;
        let out = boot(
            &format!("bench-{i:02}"),
            &loader,
            &[
                vec![Step::Expect("METRIC prompt_us="),
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect("Retype new password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send("fsbench\r"),
                Step::Expect("fsbench: done"),
                Step::Send("pipebench\r"),
                Step::Expect("pipebench: done"),
                Step::Send("membench\r"),
                Step::Expect("membench: "),
                Step::Expect("> "),
                Step::Send("ipcload\r"),
                Step::Expect("ipcload: "),
                Step::Expect("> "),
                Step::Send("netbench\r"),
                Step::Expect("netbench: "),
                Step::Expect("> "),
                Step::Send("nettest\r"),
                Step::Expect("nettest: "),
                Step::Expect("> "),
                Step::Send("fetch -o /tmp/ca.pem http://10.0.2.2:18081/ca.pem\r"),
                Step::Expect("> "),
                // three handshakes, the fastest kept (`fetch_metrics`): one varied
                // from 1.8 to 23 ms with the same code, as the Mac's TLS server was busy.
                Step::Send("fetch -v --cacert /tmp/ca.pem -o /tmp/t https://10.0.2.2:18443/bytes/10; fetch -v --cacert /tmp/ca.pem -o /tmp/t https://10.0.2.2:18443/bytes/10\r"),
                Step::Expect("> "),
                Step::Send("fetch -v --cacert /tmp/ca.pem -o /root/b https://10.0.2.2:18443/bytes/20000000\r"),
                Step::Expect("fetch: body in "),
                Step::Expect("> "),
                Step::Send("time run /usr/share/wasm/hello.wasm\r"),
                Step::Expect("real "),
                Step::Expect("> "),
                // ADR-44: TCP with a packet-filter plugin (`count`), on each engine. After
                // `time run`: the plugin's host loads /bin/wasm, which a cold start
                // must not find in the cache.
                Step::Send("cp /usr/share/wasm/netfilter/count.wasm /tmp/nf-count.wasm; netbench --plugin wasmi /tmp/nf-count.wasm\r"),
                Step::Expect("netbench: plugin wasmi"),
                Step::Expect("> "),
                Step::Send("netbench --plugin aot /usr/share/wasm/netfilter/count.wasm\r"),
                Step::Expect("netbench: plugin aot"),
                Step::Expect("> "),
                // the CPU benchmarks, native then as a module (same source).
                Step::Send("cpubench\r"),
                Step::Expect("CPU native coremark "),
                Step::Expect("> "),
                Step::Send("run --memory 32 /usr/share/wasm/cpu.wasm\r"),
                Step::Expect("CPU wasmi coremark "),
                Step::Expect("> "),
                // ADR-42: the same module compiled ahead of time, on /bin/aot.
                Step::Send("run --engine aot --env CPU_ENGINE=aot --memory 32 /usr/share/wasm/cpu.wasm\r"),
                Step::Expect("CPU aot coremark "),
                Step::Expect("> "),
                // the WebAssembly web server, 8 MB over the loopback (into /root/b: /tmp
                // holds 2 MiB).
                Step::Send("run /usr/share/wasm/examples/web.wasm &\r"),
                Step::Expect("web: serving on port 80"),
                Step::Send("fetch -v -o /root/b http://localhost/bytes/8000000; kill run\r"),
                Step::Expect("fetch: body in "),
                Step::Expect("> ")],
            ]
            .into_iter()
            .chain(
                // the headless build (the merge gates' since the desktop froze) has no
                // USB input or screen to time.
                [
                    vec![input(
                    r#"[{"type":"abs","data":{"axis":"x","value":9000}},{"type":"abs","data":{"axis":"y","value":9000}}]"#,
                ),
                Step::Expect("METRIC usb_pointer_to_screen_us="),
                Step::Expect("\n")],
                // Keys go to the window with the focus: a Terminal shows them.
                open_app(Target::Qemu, 0),
                    vec![monitor("sendkey x"),
                    Step::Expect("METRIC usb_key_to_screen_us="),
                    Step::Expect("\n")],
                ]
                .into_iter()
                .filter(|_| !headless()),
            )
            .flatten()
            .collect::<Vec<_>>(),
        )?;
        let mut m = metrics(&out);
        m.extend(fetch_metrics(&out));
        m.extend(cpu_metrics(&out)?);
        let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|&(_, v)| v);
        if let (Some(prompt), Some(tests)) = (get("prompt_us"), get("selftest_us")) {
            m.push(("boot_to_prompt_us".into(), prompt.saturating_sub(tests)));
        }
        for (k, v) in m.into_iter().filter(|(k, _)| {
            k.ends_with("_us")
                || k.ends_with("_ns")
                || k.ends_with("_ms")
                || k.ends_with("_mbps")
                || k.ends_with("_pct")
        }) {
            match samples.iter_mut().find(|(n, _)| *n == k) {
                Some((_, vs)) => vs.push(v),
                None => samples.push((k, vec![v])),
            }
        }
        eprint!("\rbench run {i}/{runs}");
    }
    eprintln!();
    let medians: Vec<(&str, u64)> = samples
        .iter_mut()
        .map(|(k, vs)| {
            vs.sort_unstable();
            (k.as_str(), vs[vs.len() / 2])
        })
        .collect();
    let mut over = Vec::new();
    for &(k, v) in &medians {
        let budget = SPEED_BUDGETS.iter().find(|(n, _)| *n == k).map(|&(_, b)| b);
        // Rates are minimums, times maximums.
        let over_budget = |b: u64| if k.ends_with("_mbps") { v < b } else { v > b };
        let flag = match budget {
            Some(b) if over_budget(b) => {
                over.push(k);
                format!("  OVER BUDGET ({b})")
            }
            Some(b) => format!("  budget {b}"),
            None => String::new(),
        };
        println!("{k:<20} {v:>10} (median of {runs}){flag}");
    }
    let json = to_json(&medians);
    fs::write(root().join("target/bench.json"), &json).map_err(|e| e.to_string())?;
    if save {
        fs::write(root().join("bench.json"), &json).map_err(|e| e.to_string())?;
        println!("saved bench.json as the new baseline");
    }
    if over.is_empty() || accel().is_none() {
        Ok(())
    } else {
        Err(format!("over speed budget: {}", over.join(", ")))
    }
}

/// `fetch -v`'s lines as metrics: `tls_connect_us` (TCP connect and TLS handshake: the fastest
/// of the session's) and `https_mbps` (the last HTTPS body: the large one).
pub(crate) fn fetch_metrics(out: &str) -> Vec<(String, u64)> {
    let number = |l: &str, after: &str| -> Option<u64> {
        let rest = &l[l.find(after)? + after.len()..];
        rest.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    let mut m = Vec::new();
    let (mut tls, mut https) = (None::<u64>, None);
    // Whose body the next "body in" line is: the HTTPS server's, or web.wasm's.
    let mut body = "https_mbps";
    for l in out.lines() {
        if l.contains("fetch: connected to localhost:80 ") {
            body = "wasm_http_mbps";
        }
        if l.contains("fetch: connected to 10.0.2.2:18443") {
            body = "https_mbps";
            if let Some(v) = number(l, " in ") {
                tls = Some(tls.map_or(v, |t: u64| t.min(v)));
            }
        }
        if l.starts_with("fetch: body in ") {
            match number(l, ", ") {
                Some(v) if body == "https_mbps" => https = Some(v),
                Some(v) => m.push((body.to_string(), v)),
                None => {}
            }
        }
        // `time run hello.wasm`, the only `time` in the session.
        if let Some(ms) = l
            .trim()
            .strip_prefix("real ")
            .and_then(|r| r.strip_suffix(" ms"))
            && let Ok(ms) = ms.parse::<f64>()
        {
            m.push(("wasm_start_us".to_string(), (ms * 1000.0) as u64));
        }
    }
    m.extend(tls.map(|v| ("tls_connect_us".to_string(), v)));
    m.extend(https.map(|v| ("https_mbps".to_string(), v)));
    m
}

/// `CPU <engine> <kernel> us=<µs> sum=<checksum>` lines (crates/cpubench)
/// as `cpu_<kernel>_<engine>_us`, and each engine's time against native code as
/// `<engine>_cpu_ratio_<kernel>_pct` (`wasm_` for wasmi: 1250 = 12.5 times slower). Every engine
/// must give native code's checksum: anything else is a miscompiled kernel.
pub(crate) fn cpu_metrics(out: &str) -> Result<Vec<(String, u64)>> {
    let mut runs: Vec<(String, String, u64, String)> = Vec::new();
    for l in out.lines() {
        let mut w = l.trim().split(' ');
        if w.next() != Some("CPU") {
            continue;
        }
        let (Some(engine), Some(kernel), Some(us), Some(sum)) =
            (w.next(), w.next(), w.next(), w.next())
        else {
            continue;
        };
        let (Some(us), Some(sum)) = (
            us.strip_prefix("us=").and_then(|v| v.parse().ok()),
            sum.strip_prefix("sum="),
        ) else {
            continue;
        };
        runs.push((
            engine.replace('-', "_"),
            kernel.to_string(),
            us,
            sum.to_string(),
        ));
    }
    let mut m = Vec::new();
    for (engine, kernel, us, sum) in &runs {
        m.push((format!("cpu_{kernel}_{engine}_us"), *us));
        if engine == "native" {
            continue;
        }
        let Some((_, _, native, want)) = runs.iter().find(|r| r.0 == "native" && r.1 == *kernel)
        else {
            continue;
        };
        if sum != want {
            return Err(format!(
                "cpu: {kernel} on {engine} gave checksum {sum}, native code {want}"
            ));
        }
        let prefix = if engine == "wasmi" { "wasm" } else { engine };
        m.push((
            format!("{prefix}_cpu_ratio_{kernel}_pct"),
            us * 100 / (*native).max(1),
        ));
    }
    Ok(m)
}
