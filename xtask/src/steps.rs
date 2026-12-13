//! The test sessions' steps and the checks of what they print (the suites' content).

use super::*;

/// WebAssembly modules (`run`, /bin/wasm): arguments and exit code, a trap that
/// ends the command only, the WASI calls offered and one that is not; then over SSH.
pub(crate) fn wasm_steps() -> Vec<Step<'static>> {
    // SIMD, and as many functions as the memory allows.
    let mut steps = wasi::steps();
    steps.extend([
        Step::Send("run /usr/share/wasm/hello.wasm a b; echo code=$?\r"),
        Step::Expect("hello from wasm"),
        Step::Expect("arg 2: b"),
        Step::Expect("code=3"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/trap.wasm; echo code=$?\r"),
        Step::Expect("trap: wasm `unreachable` instruction executed"),
        Step::Expect("code=134"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/probe.wasm\r"),
        Step::Expect("wall clock: ok"),
        Step::Expect("monotonic: ok"),
        Step::Expect("random: ok"),
        Step::Expect("env HOME: /root"),
        Step::Expect("sched_yield: 0"),
        Step::Expect("fd_dup: 52"),
        Step::Expect("> "),
        Step::Send("run /bin/wasm; echo code=$?\r"),
        Step::Expect("not a WebAssembly module"),
        Step::Expect("code=1"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/bad-imports.wasm; echo code=$?\r"),
        Step::Expect("section 2 claims 638280 entries in 86 bytes"),
        Step::Expect("code=1"),
        Step::Expect("> "),
        // the official WASI tests, and real applications, over SSH.
        Step::Do(&wasi::suite),
        Step::Do(&wasi::apps),
        // ADR-42: the same modules, compiled and signed, on /bin/aot.
        Step::Do(&aot_pass),
        // ADR-44: packet-filter plugins.
        Step::Do(&netfilter_pass),
        // files in a directory given; every way out of one blocked; a manifest
        // decides alone.
        Step::Send("mkdir /tmp/wbox; run --dir /tmp/wbox:/ /usr/share/wasm/files.wasm\r"),
        Step::Expect("files: all ok"),
        Step::Expect("> "),
        // The same on the disk (ext2): the host's e2fsck after the demo checks what a file
        // removed while open left.
        Step::Send("mkdir /root/wbox; run --dir /root/wbox:/ /usr/share/wasm/files.wasm\r"),
        Step::Expect("files: all ok"),
        Step::Expect("> "),
        Step::Send("run --dir /usr/local/share/wasm/box:/ /usr/share/wasm/escape.wasm\r"),
        Step::Expect("inside: ok"),
        Step::Expect("escape: all blocked"),
        Step::Expect("> "),
        Step::Send("run --dir /tmp:/ /usr/share/wasm/beat.wasm; echo code=$?\r"),
        Step::Expect("its manifest decides"),
        Step::Expect("code=2"),
        Step::Expect("> "),
        // sockets by a module's net rules only. Nothing given: no network; a
        // manifest's port only; the web example reached from here and from the host.
        Step::Send("run /usr/share/wasm/netprobe.wasm\r"),
        Step::Expect("netprobe: listen 2, connect 2"),
        Step::Expect("netprobe: no network"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/examples/web.wasm 82; echo code=$?\r"),
        Step::Expect("cannot listen on 82: Permission denied"),
        Step::Expect("code=1"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/examples/web.wasm &\r"),
        Step::Expect("web: serving on port 80"),
        Step::Send(
            "run --net 'connect tcp localhost:80' /usr/share/wasm/netprobe.wasm get localhost 80\r",
        ),
        Step::Expect("HTTP/1.0 200 OK"),
        Step::Expect("Hello from WebAssembly on seOS"),
        Step::Expect("netprobe: got "),
        Step::Expect("> "),
        Step::Do(&wasm_web_from_host),
        Step::Send("run /usr/share/wasm/examples/counter.wasm &\r"),
        Step::Expect("counter: counting on port 8081"),
        Step::Send(
            "run --net 'connect tcp localhost:8081' /usr/share/wasm/netprobe.wasm get localhost 8081 | grep hits; run --net 'connect tcp localhost:8081' /usr/share/wasm/netprobe.wasm get localhost 8081 | grep hits\r",
        ),
        Step::Expect("hits: 1"),
        Step::Expect("hits: 2"),
        Step::Expect("> "),
        Step::Send("echo one two three | run /usr/share/wasm/examples/wc.wasm\r"),
        Step::Expect("      1       3      14"),
        Step::Expect("> "),
        Step::Send("run --dir /etc /usr/share/wasm/examples/grep.wasm daemon /etc/services\r"),
        Step::Expect("[daemon httpd]"),
        Step::Expect("> "),
        // ten modules at once (web, counter and eight ticks) while modules fail on
        // purpose from an SSH session; every tick finishes on time.
        Step::Send("run /usr/share/wasm/tick.wasm 1 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 2 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 3 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 4 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 5 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 6 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 7 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 8 90 &\r"),
        Step::Expect("> "),
        Step::Send("ps\r"),
        Step::Expect("> "),
        Step::Do(&crash_suite),
        Step::Do(&loop_ping),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        // The prompt came before the ticks' lines: ask for a new one.
        Step::Send("\r"),
        Step::Expect("> "),
        // A process is named as the command was: `run`.
        Step::Send("kill run; echo kill-code=$?\r"),
        Step::Expect("kill-code=0"),
        Step::Expect("> "),
        // ADR-39: processes that grab all the RAM, sockets, TCP buffers, open
        // files and shared tokens they are given; meanwhile a new SSH session logs in and
        // works. Every process's memory comes back (the host compares the two `free`s).
        // a heap gives memory back (but for its 8 MiB slack).
        Step::Send("shrink\r"),
        Step::Expect("shrink: given back"),
        Step::Expect("> "),
        Step::Send("free | grep KiB > /root/free-before; grab mem &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab socks &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab tcp &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab files &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab shares &\r"),
        Step::Expect("grab: holding "),
        Step::Do(&ssh_under_grab),
        Step::Send("kill grab; echo kill-code=$?\r"),
        Step::Expect("kill-code=0"),
        Step::Send("sleep 1; free | grep KiB > /root/free-after; echo free-saved\r"),
        Step::Expect("free-saved"),
        Step::Expect("> "),
        // A WebAssembly daemon for svcmgr from the next boot (the reboot below).
        Step::Send(
            "mkdir /var/lib/beat; echo '[daemon beat]' >> /etc/services; echo 'binary = /bin/wasm' >> /etc/services; echo 'args = /usr/share/wasm/beat.wasm' >> /etc/services; echo 'user = root' >> /etc/services; echo beat-set\r",
        ),
        Step::Expect("beat-set"),
        Step::Expect("> "),
        Step::Do(&wasm_over_ssh),
    ]);
    steps
}

/// the host's `GET /` of the WebAssembly web server (`web.wasm` on the guest's
/// port 80, the host's 8080), as a browser on the Mac does; then 8 MB from it, timed.
pub(crate) fn wasm_web_from_host() -> Result {
    use std::io::{Read, Write};
    let get = |path: &str| -> std::result::Result<Vec<u8>, String> {
        let mut s = std::net::TcpStream::connect("127.0.0.1:8080")
            .map_err(|e| format!("port 8080: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        write!(s, "GET {path} HTTP/1.0\r\n\r\n").map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        s.read_to_end(&mut out)
            .map_err(|e| format!("GET {path}: {e}"))?;
        Ok(out)
    };
    let page = String::from_utf8_lossy(&get("/")?).into_owned();
    if !page.starts_with("HTTP/1.0 200 OK") || !page.contains("Hello from WebAssembly on seOS") {
        return Err(format!("wasm web page from the host: {page:?}"));
    }
    let start = Instant::now();
    let body = get("/bytes/8000000")?;
    let secs = start.elapsed().as_secs_f64();
    if body.len() < 8_000_000 {
        return Err(format!("wasm web: {} bytes of 8000000", body.len()));
    }
    println!(
        "wasm web: page from the host through 8080; 8 MB in {:.0} ms ({:.1} MB/s)",
        secs * 1000.0,
        8.0 / secs
    );
    Ok(())
}

/// each way `crash.wasm` fails ends that module only, with its own exit code; the
/// SSH session that ran them goes on. While one loops, the gateway answers `ping` within 1 ms;
/// afterwards the WebAssembly web server still serves the host.
pub(crate) fn crash_suite() -> Result {
    let crash = "/usr/share/wasm/crash.wasm";
    let line = format!(
        "run {crash} oob; echo oob=$?; run {crash} stack; echo stack=$?; run {crash} alloc; echo alloc=$?; \
         run --fuel 200 {crash} clock; echo clock=$?"
    );
    let (code, out) = ssh_run(&["root@127.0.0.1", &line], &[], None)?;
    for want in ["oob=134", "stack=134", "alloc=134", "clock=152"] {
        if !out.contains(want) {
            return Err(format!(
                "crash.wasm over SSH: no {want:?} in {out:?} (exit {code})"
            ));
        }
    }
    // The endless loop alone, timed on the host (SSH's own time included).
    let start = Instant::now();
    let (_, out) = ssh_run(
        &[
            "root@127.0.0.1",
            &format!("run --fuel 200 {crash} loop; echo loop=$?"),
        ],
        &[],
        None,
    )?;
    if !out.contains("loop=152") {
        return Err(format!("crash.wasm loop over SSH: {out:?}"));
    }
    println!(
        "crash: oob, stack, alloc trapped (134); loop and clock stopped (152); 200 M instructions in {:.1} s",
        start.elapsed().as_secs_f64()
    );
    wasm_web_from_host()
}

/// ADR-42: the WebAssembly tests again on `/bin/aot`, over SSH: the official WASI
/// tests, the applications, files and the escape tests, traps and CPU limits, and the ways a
/// compiled module is refused (`sectest` checks the signature itself).
pub(crate) fn aot_pass() -> Result {
    AOT.store(true, Ordering::Relaxed);
    let r = aot_checks();
    AOT.store(false, Ordering::Relaxed);
    r
}

/// ADR-44: packet-filter plugins, on `wasmi` (a copy with no `.aot` beside it) and
/// on `aot`: `block` drops what goes to QEMU's DNS address while SSH (through 10.0.2.2) goes
/// on, and lets it through again once unloaded; a plugin that traps, or never answers, costs
/// nothing but its default (frames pass) and goes.
pub(crate) fn netfilter_pass() -> Result {
    let ssh = |cmd: &str| -> Result<String> {
        let (_, out) = ssh_run(&["root@127.0.0.1", cmd], &[], None)?;
        Ok(out.replace("\r\n", "\n"))
    };
    let nf = "/usr/share/wasm/netfilter";
    let ok = |out: &str, wants: &[&str]| -> Result {
        match wants.iter().find(|w| !out.contains(*w)) {
            Some(w) => Err(format!("netfilter: no {w:?} in {out:?}")),
            None => Ok(()),
        }
    };
    for (engine, plugin) in [
        ("wasm", "/tmp/nf-block.wasm".to_string()),
        ("aot", format!("{nf}/block.wasm")),
    ] {
        let out = ssh(&format!(
            "cp {nf}/block.wasm /tmp/nf-block.wasm; echo before; ping -c 1 10.0.2.3 | grep received; \
             fw plugin load {plugin} {nf}/test-blocked.txt; echo during; ping -c 2 10.0.2.3 | grep received; \
             echo gateway; ping -c 1 10.0.2.2 | grep received; fw plugin list; fw plugin unload; sleep 1; \
             echo after; ping -c 1 10.0.2.3 | grep received; fw plugin list"
        ))?;
        ok(
            &out,
            &[
                "before\n1 sent, 1 received",
                "attached (pid",
                &format!(", {engine})"),
                "during\n2 sent, 0 received",
                "gateway\n1 sent, 1 received",
                "after\n1 sent, 1 received",
                "no plugin is loaded",
            ],
        )
        .map_err(|e| format!("{e} ({engine})"))?;
        if !out.contains(" dropped") || out.contains(" 0 dropped") {
            return Err(format!(
                "netfilter ({engine}): block counted no drop: {out:?}"
            ));
        }
    }
    // Failures: the network goes on, the plugin goes.
    for mode in ["trap", "loop"] {
        let out = ssh(&format!(
            "fw plugin load {nf}/faulty.wasm {nf}/{mode}.txt; echo ping; ping -c 3 10.0.2.3 | grep received; \
             sleep 2; fw plugin list; echo gateway; ping -c 1 10.0.2.2 | grep received"
        ))?;
        ok(
            &out,
            &[
                "attached (pid",
                "ping\n3 sent,",
                "no plugin is loaded",
                "gateway\n1 sent, 1 received",
            ],
        )
        .map_err(|e| format!("{e} (faulty {mode})"))?;
        // Its frames got the default: they passed.
        if out.contains("3 sent, 0 received") {
            return Err(format!("netfilter: faulty {mode}: nothing passed: {out:?}"));
        }
    }
    println!(
        "netfilter: block on wasmi and aot (dropped, then let through once unloaded); a plugin that traps or loops: the network went on, the plugin went"
    );
    Ok(())
}

pub(crate) fn aot_checks() -> Result {
    let ssh = |cmd: &str| -> Result<String> {
        let (_, out) = ssh_run(&["root@127.0.0.1", cmd], &[], None)?;
        Ok(out.replace("\r\n", "\n"))
    };
    let w = "/usr/share/wasm";
    let run = run_cmd();
    let checks: &[(String, &[&str])] = &[
        (
            format!("{run} {w}/hello.wasm a b; echo code=$?"),
            &["hello from wasm", "arg 2: b", "code=3"],
        ),
        (
            format!("{run} {w}/hello.aot; echo code=$?"),
            &["arg 0: /usr/share/wasm/hello.aot", "code=3"],
        ),
        (
            format!("{run} {w}/trap.wasm; echo code=$?"),
            &[
                "trap: wasm trap: wasm `unreachable` instruction executed",
                "code=134",
            ],
        ),
        (
            format!("{run} {w}/probe.wasm"),
            &[
                "wall clock: ok",
                "monotonic: ok",
                "random: ok",
                "sched_yield: 0",
                "fd_dup: 52",
            ],
        ),
        (
            format!("{run} {w}/simd.wasm; echo code=$?"),
            &["simd: ok", "code=0"],
        ),
        (
            format!("rm -r /tmp/abox; mkdir /tmp/abox; {run} --dir /tmp/abox:/ {w}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("rm -r /root/abox; mkdir /root/abox; {run} --dir /root/abox:/ {w}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("{run} --dir /usr/local/share/wasm/box:/ {w}/escape.wasm"),
            &["inside: ok", "escape: all blocked"],
        ),
        (
            format!("{run} {w}/netprobe.wasm"),
            &["netprobe: listen 2, connect 2", "netprobe: no network"],
        ),
        (
            format!(
                "{run} {w}/crash.wasm oob; echo oob=$?; {run} {w}/crash.wasm stack; echo stack=$?; \
                 {run} {w}/crash.wasm alloc; echo alloc=$?; {run} --fuel 200 {w}/crash.wasm clock; echo clock=$?; \
                 {run} --fuel 200 {w}/crash.wasm loop; echo loop=$?"
            ),
            &["oob=134", "stack=134", "alloc=134", "clock=152", "loop=152"],
        ),
        // Refused: no .aot beside the .wasm; an .aot compiled from another module.
        (
            format!("cp {w}/hello.wasm /tmp/h.wasm; {run} /tmp/h.wasm; echo code=$?"),
            &["/tmp/h.aot: not found", "code=1"],
        ),
        (
            format!("cp {w}/trap.aot /tmp/h.aot; {run} /tmp/h.wasm; echo code=$?"),
            &["/tmp/h.aot: not compiled from /tmp/h.wasm", "code=1"],
        ),
        // A manifest may ask for it (beat's box, with `engine = "aot"` added).
        (
            format!(
                "rm -r /tmp/ab; mkdir /tmp/ab; cp {w}/hello.wasm /tmp/ab/h.wasm; cp {w}/hello.aot /tmp/ab/h.aot; \
                 echo 'engine = \"aot\"' > /tmp/ab/h.toml; run /tmp/ab/h.wasm x; echo code=$?; ps"
            ),
            &["arg 1: x", "code=3"],
        ),
    ];
    for (cmd, wants) in checks {
        let out = ssh(cmd)?;
        if let Some(missing) = wants.iter().find(|w| !out.contains(*w)) {
            return Err(format!("aot: {cmd}: no {missing:?} in {out:?}"));
        }
    }
    // the modules wasmi 2.0.2 got wrong (vendor/wasmi_ir) give the same answers here.
    let out = ssh(&wasi::REGRESS
        .trim_end_matches('\r')
        .replace("run ", "run --engine aot "))?;
    for want in ["store-lane=0", "f1=134", "f2=134", "f3=134", "f4=134"] {
        if !out.contains(want) {
            return Err(format!("aot: regression modules: no {want:?} in {out:?}"));
        }
    }
    // ADR-43: a WASI Preview 2 component; `run` sends it to /bin/aot by itself.
    // Its `exit(3)` ends with 1: WASI 0.2's `exit` takes ok or error (`exit-with-code` is still
    // unstable), as on Wasmtime elsewhere.
    let p = format!("{w}/p2");
    let components: [(String, &[&str]); 9] = [
        (
            format!("run {p}/hello.wasm a b; echo code=$?"),
            &["hello from wasm", "arg 2: b", "code=1"],
        ),
        (
            format!("run --env HOME=/h {p}/probe2.wasm"),
            &["wall clock: ok", "sleep: ok", "env HOME: /h", "to stderr"],
        ),
        // wasi:filesystem, in memory and on ext2; every way out of the box blocked.
        (
            format!("rm -r /tmp/pbox; mkdir /tmp/pbox; run --dir /tmp/pbox:/ {p}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("rm -r /root/pbox; mkdir /root/pbox; run --dir /root/pbox:/ {p}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("run --dir /usr/local/share/wasm/box:/ {p}/escape2.wasm"),
            &["inside: ok", "hard link in: ok", "escape2: all blocked"],
        ),
        // wasi:sockets: nothing without rules; TCP and UDP to itself with them, nothing more.
        (
            format!("run {p}/netprobe2.wasm none"),
            &["netprobe2: no network"],
        ),
        (
            format!(
                "run --net 'listen tcp 5600' --net 'connect tcp localhost:5600' --net 'listen udp 5601' \
                 --net 'connect udp localhost:5601' {p}/netprobe2.wasm loop 5600"
            ),
            &[
                "tcp: ok",
                "udp: ok",
                "other port: blocked",
                "lookup of another name: blocked",
            ],
        ),
        // The crash suite: a trap ends with 134, the CPU limit with 152, as for modules.
        (
            format!(
                "run {p}/crash.wasm oob; echo oob=$?; run {p}/crash.wasm stack; echo stack=$?; \
                 run {p}/crash.wasm alloc; echo alloc=$?; run --fuel 200 {p}/crash.wasm clock; echo clock=$?; \
                 run --fuel 200 {p}/crash.wasm loop; echo loop=$?"
            ),
            &["oob=134", "stack=134", "alloc=134", "clock=152", "loop=152"],
        ),
        // wasi:http: served on its `listen tcp` port, one store per request; outgoing requests
        // where a rule allows (counter.wasm on 8081), refused elsewhere. The count goes after:
        // the console demo expects counter.wasm's first hit.
        (
            format!(
                "run {w}/examples/counter.wasm & run --net 'listen tcp 8082' --net 'connect tcp localhost:8081' \
                 {w}/examples/hello_http.wasm & sleep 2; fetch http://localhost:8082/; \
                 fetch -H 'X-Test: yes' http://localhost:8082/echo?x=1; fetch http://localhost:8082/proxy/localhost:8081; \
                 fetch http://localhost:8082/proxy/localhost:22; fetch http://localhost:8082/nope; kill aot; kill run; \
                 rm /var/lib/counter/hits"
            ),
            &[
                "Hello from a WASI 0.2 component on seOS",
                "Get /echo?x=1",
                "x-test: yes",
                "proxy: localhost:8081 answered 200",
                "proxy: localhost:22: ErrorCode::HttpRequestDenied",
                "HTTP/1.1 502 Bad Gateway",
                "not found",
            ],
        ),
    ];
    // `https://` from a component: the host's test CA trusted through
    // /etc/ssl/ca.pem (root's), a certificate it signed accepted, a self-signed one refused.
    let https = format!(
        "fetch -o /etc/ssl/ca.pem http://10.0.2.2:18081/ca.pem; run --net 'listen tcp 8083' \
         --net 'connect tcp 10.0.2.2:18443' --net 'connect tcp 10.0.2.2:18445' {w}/examples/hello_http.wasm & \
         sleep 2; fetch http://localhost:8083/proxy-https/10.0.2.2:18443; \
         fetch http://localhost:8083/proxy-https/10.0.2.2:18445; kill aot; rm /etc/ssl/ca.pem"
    );
    let components = components.into_iter().chain([(
        https,
        &[
            "proxy: 10.0.2.2:18443 answered",
            "proxy: 10.0.2.2:18445: ErrorCode::TlsCertificateError",
        ][..],
    )]);
    for (cmd, wants) in components {
        let out = ssh(&cmd)?;
        if let Some(missing) = wants.iter().find(|w| !out.contains(*w)) {
            return Err(format!("aot: component: {cmd}: no {missing:?} in {out:?}"));
        }
    }
    println!(
        "aot: components (WASI 0.2): hello, probe2, files (memory, ext2), escape2, netprobe2 (none, TCP, UDP), crash (134/152), hello_http (served, proxy, refused, https): ok"
    );
    // stdin from a pipe or a file reaches the module across `exec` (the tokens of the
    // streams outlive the program replaced until the new one has them: `init::EXEC_DONE`).
    let out = ssh(&format!(
        "echo one two three | {run} {w}/examples/wc.wasm; echo pipe=$?; \
         {run} {w}/examples/wc.wasm < {w}/examples/web.toml; echo file=$?"
    ))?;
    if !out.contains("1       3      14") || !out.contains("pipe=0") || !out.contains("file=0") {
        return Err(format!("aot: stdin across exec: {out:?}"));
    }
    // `run` execs /bin/aot. While the module runs there is one process, `aot`, in
    // `run`'s place (no `run` waiting with its memory); `kill aot` ends it.
    let out = ssh(&format!(
        "{run} --fuel 0 {w}/crash.wasm loop & sleep 1; ps; kill aot; echo killed=$?; sleep 1; ps"
    ))?;
    let (during, after) = out.split_once("killed=").unwrap_or((&out, ""));
    let named = |text: &str, name: &str| {
        text.lines()
            .any(|l| l.split_whitespace().any(|w| w == name))
    };
    if !named(during, "aot")
        || named(during, "run")
        || !after.starts_with('0')
        || named(after, "aot")
    {
        return Err(format!("aot: exec: {out:?}"));
    }
    println!(
        "aot: hello, trap, probe, simd, files, escape, netprobe, crash (134/152), refusals, manifest, regressions, exec: ok"
    );
    wasi::suite()?;
    wasi::suite_p2()?;
    wasi::apps()
}

/// a module loops with no CPU limit while the gateway is pinged; it runs below the
/// other programs (`init::NICE`), so the replies stay within 1 ms. The ten modules run on.
/// the median of 20 replies is judged, not the slowest (see `Step::PingMedian`).
pub(crate) fn loop_ping() -> Result {
    let crash = "/usr/share/wasm/crash.wasm";
    // A module loops (no CPU limit) while the gateway is pinged.
    let (_, out) = ssh_run(
        &[
            "root@127.0.0.1",
            // Started as `wasm` so that `kill wasm` ends it alone (web.wasm runs as `run`).
            &format!("wasm --fuel 0 {crash} loop & ping -c 20 10.0.2.2; kill wasm"),
        ],
        &[],
        None,
    )?;
    let mut times = ping_times(&out);
    times.sort_unstable();
    let (Some(&median), Some(&worst)) = (times.get(times.len() / 2), times.last()) else {
        return Err(format!("ping while a module loops: no reply ({out:?})"));
    };
    if times.len() < 20 || median > 1000 {
        return Err(format!(
            "ping while a module loops: median {median} µs, slowest {worst} µs ({out:?})"
        ));
    }
    println!(
        "crash: ping to the gateway while a module loops: median {median} µs, slowest {worst} µs"
    );
    Ok(())
}

/// while `grab` processes hold all they were given, a new SSH session from the host
/// logs in, opens a file, runs a program and reaches the network.
pub(crate) fn ssh_under_grab() -> Result {
    let (code, out) = ssh_run(
        &[
            "root@127.0.0.1",
            // `/etc/services` is always there (`/etc/hostname` only once `hostname` set it).
            "head -1 /etc/services && hello && fetch -o /root/g http://10.0.2.2:18081/ca.pem && echo under-grab-ok",
        ],
        &[],
        None,
    )?;
    if code != 0 || !out.contains("under-grab-ok") {
        return Err(format!("SSH while grab holds everything: {code} {out:?}"));
    }
    println!("grab: a new SSH session worked while every share was taken");
    Ok(())
}

/// `run hello.wasm` in an SSH session: its output and exit code come back (the earlier goal).
pub(crate) fn wasm_over_ssh() -> Result {
    let (code, out) = ssh_run(
        &["root@127.0.0.1", "run /usr/share/wasm/hello.wasm over-ssh"],
        &[],
        None,
    )?;
    if code != 3 || !out.contains("hello from wasm") || !out.contains("arg 1: over-ssh") {
        return Err(format!("run hello.wasm over SSH: {code} {out:?}"));
    }
    println!("wasm: hello.wasm over SSH, exit code 3");
    Ok(())
}

/// SFTP (scp and sftp from the host), ssh-keygen, /tmp's size.
pub(crate) fn sftp_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send(
            "rm /root/gk /root/gk.pub; ssh-keygen -t ed25519 -f /root/gk -N '' -C seos-key\r",
        ),
        Step::Expect("The key fingerprint is:"),
        Step::Expect("seos-key"),
        Step::Expect("> "),
        Step::Do(&keygen_check),
        // bob's password before the big transfer (and again after it, in sftp_permissions).
        Step::Do(&|| {
            let one = sftp_dir().join("early");
            fs::write(&one, b"early\n").map_err(|e| e.to_string())?;
            let one = one.display().to_string();
            let (code, out) = ssh_tool(
                "scp",
                &["-q", &one, "bob@127.0.0.1:/tmp/early"],
                &[],
                Some("bob-pw"),
            )?;
            println!("bob before the big transfer: {code} {out:?}");
            Ok(())
        }),
        Step::Do(&sftp_big),
        Step::Send("ls -l /root | grep ' big'\r"),
        Step::Expect(" 50331648 "),
        Step::Expect("> "),
        Step::Send("rm /root/big; echo big-gone\r"),
        Step::Expect("big-gone"),
        Step::Do(&sftp_batch),
        Step::Do(&|| {
            if let Err(e) = sftp_permissions() {
                println!("{e}");
                SSH_FAILURES.lock().unwrap().push(e);
            }
            Ok(())
        }),
        // What the checks left in /tmp (2 MiB) goes, for the steps after.
        Step::Send(
            "tail -n 12 /var/log/sshd.log; ls -l /tmp; rm /tmp/one /tmp/three /tmp/early; echo perm-log-end\r",
        ),
        Step::Expect("perm-log-end"),
        Step::Expect("> "),
        Step::Do(&sftp_garbage),
        Step::Send("svc list | grep sshd\r"),
        Step::Expect("sshd       daemon"),
        Step::Expect("> "),
        Step::Send("tail -n 30 /var/log/sshd.log; echo sshd-log-end\r"),
        Step::Expect("sshd-log-end"),
        Step::Expect("> "),
        Step::Do(&ssh_report),
    ]
}

/// the firewall (inbound blocked, then allowed; outbound by uid) and the daemon
/// (`httpd --tls` from `/etc/services`, reached from the guest and from the host's curl,
/// started again after `kill`).
pub(crate) fn firewall_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("fw list\r"),
        Step::Expect("allow = in tcp port 80"),
        Step::Expect("blocked: "),
        // nc first in the line: it has the keyboard, so Ctrl+C ends it.
        Step::Send("nc -l 81\r"),
        Step::Do(&|| tcp_probe(81, "blocked-probe")),
        Step::Expect("net: fw: blocked in tcp from 10.0.2.2 to port 81"),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("fw allow in tcp port 82\r"),
        Step::Expect("fw: 6 rules loaded"),
        Step::Send("echo | nc -l 82\r"),
        Step::Do(&|| tcp_probe(82, "allowed-probe")),
        Step::Expect("allowed-probe"),
        Step::Expect("> "),
        Step::Send("fw deny out tcp port 25 uid 0; fw deny out tcp port 26 uid 1001\r"),
        Step::Expect("fw: 8 rules loaded"),
        Step::Send("echo x | nc -w 2 10.0.2.2 25\r"),
        Step::Expect("permission denied"),
        // Another user's rule does not apply to root: the host refuses instead.
        Step::Send("echo x | nc -w 2 10.0.2.2 26\r"),
        Step::Expect("connection refused"),
        Step::Send("fw list | grep 'port 25'\r"),
        Step::Expect("uid 0  (1 hits)"),
        // The daemon: running, reached from here and from the host, back after a kill.
        Step::Send("svc list\r"),
        Step::Expect("httpd      daemon"),
        Step::Send("fetch --cacert /etc/ssl/httpd.pem https://localhost:8443/\r"),
        Step::Expect("Hello from seOS"),
        Step::Send("nc 10.0.2.2 18092 < /etc/ssl/httpd.pem\r"),
        Step::Expect("cert-saved "),
        Step::Expect(" bytes"),
        Step::Do(&https_from_host),
        Step::Send("kill httpd\r"),
        Step::Expect("svcmgr: httpd ended (killed)"),
        Step::Expect("svcmgr: started httpd"),
        // ADR-46: the service manager ends; init starts it again, and the new one
        // takes over the daemons (still running) and supervises them.
        Step::Send("kill svcmgr\r"),
        Step::Expect("svcmgr ended"),
        Step::Expect("svcmgr: took over httpd"),
        Step::Send("svc list\r"),
        Step::Expect("svcmgr     running"),
        Step::Expect("httpd      daemon"),
        Step::Send("kill httpd\r"),
        Step::Expect("svcmgr: httpd ended (killed)"),
        Step::Expect("svcmgr: started httpd"),
        // one restart's backoff does not hold another's. httpd's second crash
        // waits 100 ms; sshd's first starts it again at once, so before httpd.
        Step::Send("kill httpd; kill sshd\r"),
        Step::Expect("httpd ended (killed); starting it again in 100 ms"),
        Step::Expect("svcmgr: started sshd"),
        Step::Expect("svcmgr: started httpd"),
        Step::Send(
            "sleep 1; fetch --cacert /etc/ssl/httpd.pem https://localhost:8443/ | grep Hello\r",
        ),
        Step::Expect("<h1>Hello from seOS</h1>"),
        // a svcmgr that died between a daemon's start and saving its pid (here: its
        // state file gone): the next one adopts its children by program, and starts no second.
        Step::Send("sleep 1; rm /tmp/svcmgr.state; kill svcmgr\r"),
        Step::Expect("svcmgr ended"),
        Step::Expect("svcmgr: took over httpd"),
        Step::Expect("svcmgr: took over sshd"),
        Step::Expect("not saved)"),
        // One httpd: a line "1" (other lines, such as net's, may come between it and the echo).
        Step::Send("ps | grep httpd | wc -l\r"),
        Step::Expect("\r\n1\r\n"),
        Step::Expect("> "),
        Step::Send("ls -l /etc/ssl\r"),
        Step::Expect("-rw------- root"),
        Step::Expect("httpd.key"),
    ]
}

/// `sshd` from the host's OpenSSH: a key, a password, a wrong password, a session on
/// a pseudo-terminal (Ctrl+C reaches it), garbage; IPv6 inside the guest (QEMU cannot forward
/// an IPv6 port of the host).
pub(crate) fn ssh_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("ptytest\r"),
        Step::Expect("ptytest: shell on tty"),
        Step::Expect("> "),
        Step::Send("svc list\r"),
        Step::Expect("sshd       daemon"),
        Step::Send("cat /etc/ssh/ssh_host_ed25519_key.pub; ls -l /etc/ssh\r"),
        Step::Expect("ssh-ed25519 AAAA"),
        Step::Expect("-rw------- root"),
        ssh_authorize_step(),
        Step::Expect("keys-set"),
        Step::Do(&|| {
            ssh_expect(
                "key",
                &["root@127.0.0.1", "echo hello-from-ssh; id"],
                &[],
                None,
                &["hello-from-ssh", "uid=0(root)"],
            )
        }),
        Step::Do(&|| {
            ssh_expect(
                "password",
                &["root@127.0.0.1", "echo password-ok"],
                &[],
                Some("root-pw"),
                &["password-ok"],
            )
        }),
        Step::Do(
            &|| match ssh_run(&["root@127.0.0.1", "echo no"], &[], Some("wrong")) {
                Ok((code, out)) if code != 0 && !out.contains("no\n") => Ok(()),
                Ok((_, out)) => Err(format!("ssh with a wrong password: {out:?}")),
                Err(e) => Err(e),
            },
        ),
        // The command's exit status reaches the client (sunset patched: docs/deps.md).
        Step::Do(
            &|| match ssh_run(&["root@127.0.0.1", "exit 3"], &[], None) {
                Ok((3, _)) => {
                    println!("ssh exit status: ok");
                    Ok(())
                }
                Ok((code, out)) => Err(format!("ssh 'exit 3' gave {code}: {out:?}")),
                Err(e) => Err(e),
            },
        ),
        Step::Send("cat /var/log/sshd.log; echo sshd-log-end\r"),
        Step::Expect("sshd-log-end"),
        Step::Expect("> "),
        Step::Do(&ssh_report),
        Step::Send("logs | grep 'sshd:'\r"),
        Step::Expect("sshd: failed password for \"root\" from 10.0.2.2"),
        Step::Expect("sshd: root (uid 0) from 10.0.2.2"),
        // A session on a pseudo-terminal: a command, then Ctrl+C ends `sleep`, the shell goes on.
        Step::Do(&|| {
            ssh_expect(
                "pty",
                &["-tt", "root@127.0.0.1"],
                &[
                    "echo pty-ok\r",
                    "sleep 30\r",
                    "\x03",
                    "echo after-ctrl-c\r",
                    "exit\r",
                ],
                None,
                &["pty-ok", "after-ctrl-c"],
            )
        }),
        Step::Do(&ssh_garbage),
        // IPv6: the banner on ::1.
        Step::Send("nc -w 2 ::1 22\r"),
        Step::Expect("SSH-2.0-Sunset"),
        Step::Expect("> "),
        Step::Send("cat /var/log/sshd.log; echo sshd-log-end\r"),
        Step::Expect("sshd-log-end"),
        Step::Expect("> "),
        Step::Do(&ssh_report),
    ]
}

/// TCP connections from the host to the guest's port 80 (through 8080), for
/// `capture` to see; nothing need listen there.
pub(crate) fn host_poke() -> Result {
    std::thread::sleep(Duration::from_millis(1500));
    for _ in 0..3 {
        if let Ok(s) = std::net::TcpStream::connect("127.0.0.1:8080") {
            let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
            let _ = std::io::Read::read(&mut &s, &mut [0u8; 16]);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// the capture file from the guest, read by the host's `tcpdump`.
pub(crate) fn check_pcap() -> Result {
    let out = Command::new("tcpdump")
        .args(["-n", "-r"])
        .arg(pcap_file())
        .output()
        .map_err(|e| format!("tcpdump: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let packets = text.lines().filter(|l| l.contains(".80")).count();
    println!(
        "tcpdump -r: {} packets, {packets} on port 80",
        text.lines().count()
    );
    if out.status.success() && packets > 0 {
        Ok(())
    } else {
        Err(format!(
            "tcpdump -r {}: {}{}",
            pcap_file().display(),
            text,
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// the host measures the guest's `netperf -s -p 80` (through 8080).
pub(crate) fn netperf_from_host() -> Result {
    use std::io::{Read, Write};
    std::thread::sleep(Duration::from_secs(1));
    let mut s =
        std::net::TcpStream::connect("127.0.0.1:8080").map_err(|e| format!("port 8080: {e}"))?;
    s.write_all(b"NETPERF tcp 1\n").map_err(|e| e.to_string())?;
    let block = vec![0u8; 64 << 10];
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        s.write_all(&block).map_err(|e| e.to_string())?;
    }
    s.shutdown(std::net::Shutdown::Write)
        .map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    println!("netperf from the host: {}", reply.trim());
    if reply.starts_with("RESULT ") {
        Ok(())
    } else {
        Err(format!("netperf -s answered {reply:?}"))
    }
}

/// dig, traceroute, capture (its file read by the host's tcpdump),
/// netperf both ways, and fetch's POST, headers, HEAD, resume, redirects and proxy.
pub(crate) fn diag_steps() -> Vec<Step<'static>> {
    vec![
        // ADR-47: a program that never blocks, with no CPU limit. The shell (with
        // the focus, a step above it) still echoes keys at once, and net answers within 1 ms.
        Step::Send("spin &\r"),
        Step::Expect("> "),
        Step::Echo("echo spinning", 16_000),
        Step::Send("\r"),
        Step::Expect("\nspinning"),
        Step::Send("ping -c 20 10.0.2.2\r"),
        Step::PingMedian(1_000),
        Step::Send("kill spin\r"),
        Step::Expect("> "),
        Step::Online("dig example.com\r", "status: NOERROR"),
        Step::Expect("ANSWER SECTION"),
        // QEMU: 10.0.2.3; VirtualBox: the host's own server.
        Step::Expect(";; SERVER: "),
        Step::Expect("#53"),
        Step::Online("dig example.com MX\r", "IN\tMX\t"),
        Step::Send("dig no-such-name.invalid\r"),
        Step::Expect("status: NXDOMAIN"),
        Step::Send("traceroute -m 3 127.0.0.1\r"),
        Step::Expect(" 1  127.0.0.1  "),
        Step::Expect("> "),
        // QEMU's NAT answers for 8.8.8.8 at hop 1; VirtualBox's shows the real routers.
        Step::Send("traceroute -I -m 2 8.8.8.8\r"),
        Step::Expect("traceroute to 8.8.8.8"),
        Step::Expect(" 1  "),
        Step::Expect(" ms"),
        Step::Expect("> "),
        // Frames the host sends to port 80, as one line each, then into a file for tcpdump.
        Step::Send("capture -c 2 -t 6 tcp port 80\r"),
        Step::Do(&host_poke),
        Step::Expect(".80 [S]"),
        Step::Expect("capture: 2 packets"),
        Step::Send("capture -t 5 -w /root/a.pcap tcp port 80\r"),
        Step::Do(&host_poke),
        Step::Expect("capture: "),
        Step::Send("nc 10.0.2.2 18091 < /root/a.pcap\r"),
        Step::Expect("pcap-saved "),
        Step::Expect(" bytes"),
        Step::Do(&check_pcap),
        Step::Send("netperf -c 10.0.2.2 -p 15001 -t 2\r"),
        Step::Expect("netperf: the server received"),
        Step::Send("netperf -c 10.0.2.2 -u -p 15001 -t 2 -b 5\r"),
        Step::Expect("netperf: the server received"),
        Step::Expect("jitter"),
        Step::Send("netperf -s -p 80\r"),
        Step::Expect("TCP server on port 80"),
        Step::Do(&netperf_from_host),
        Step::Expect(" bytes in "),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("fetch -d hello http://10.0.2.2:18081/echo\r"),
        Step::Expect("POST /echo x-test=- hello"),
        Step::Send(
            "echo filedata > /root/d; fetch -X PUT -H 'X-Test: yes' -d @/root/d http://10.0.2.2:18081/echo\r",
        ),
        Step::Expect("PUT /echo x-test=yes filedata"),
        Step::Send("fetch -I http://10.0.2.2:18081/bytes/100\r"),
        Step::Expect("Content-Length: 100"),
        Step::Send(
            "fetch -o /root/r http://10.0.2.2:18081/bytes/400; fetch -C - -o /root/r http://10.0.2.2:18081/bytes/1000; ls -l /root | grep ' r'\r",
        ),
        Step::Expect("206 Partial Content (600 bytes)"),
        Step::Expect("     1000  2"),
        Step::Send("fetch -C - -o /root/r http://10.0.2.2:18081/bytes/1000\r"),
        Step::Expect("already complete"),
        Step::Send("fetch -o /root/rd http://10.0.2.2:18081/redirect/19\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (10 bytes)"),
        Step::Send("fetch -o /root/rd http://10.0.2.2:18081/redirect/20\r"),
        Step::Expect("more than 20 redirects"),
        // Through the proxy: the guest's 127.0.0.1 has no server on 18081, the host's has.
        Step::Send("export http_proxy=10.0.2.2:18082 https_proxy=10.0.2.2:18082\r"),
        Step::Send("fetch -v http://127.0.0.1:18081/bytes/50 > /root/p\r"),
        Step::Expect("via proxy 10.0.2.2:18082"),
        Step::Expect("fetch: HTTP/1.1 200 OK (50 bytes)"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/70 > /root/p\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (70 bytes)"),
        Step::Do(
            &|| match PROXY_USED.load(std::sync::atomic::Ordering::Relaxed) {
                n if n >= 2 => Ok(()),
                n => Err(format!("the test proxy served {n} requests, not 2")),
            },
        ),
        Step::Send("export http_proxy= https_proxy=\r"),
        Step::Expect("> "),
    ]
}

/// the host connects to the guest's `nc -l 80` through port 8080, sends a line and
/// the end of data; the guest's `nc` prints the line and ends.
pub(crate) fn nc_from_host() -> Result {
    use std::io::{Read, Write};
    let mut last = String::new();
    // The NAT accepts at once even if nothing listens in the guest yet: give nc time to start.
    std::thread::sleep(Duration::from_secs(1));
    for _ in 0..50 {
        match std::net::TcpStream::connect("127.0.0.1:8080") {
            Ok(mut s) => {
                s.write_all(b"ping-from-host\n")
                    .map_err(|e| e.to_string())?;
                s.shutdown(std::net::Shutdown::Write)
                    .map_err(|e| e.to_string())?;
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut rest = Vec::new();
                let _ = s.read_to_end(&mut rest);
                return Ok(());
            }
            Err(e) => last = e.to_string(),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("port 8080: {last}"))
}

pub(crate) fn tls_dir() -> PathBuf {
    root().join("target/tls-test")
}

/// The test host's HTTPS servers (`support/tls-test-server.py`) with certificates made
/// now by `openssl`: a test CA (served at http://10.0.2.2:18081/ca.pem), a certificate it signed
/// for 10.0.2.2 (port 18443), one for another name (18444), a self-signed one (18445) and one
/// from another CA (18446). The server ends when xtask does (its stdin closes).
pub(crate) fn tls_server() -> Result {
    use std::io::{BufRead, BufReader};
    static STARTED: std::sync::OnceLock<std::process::ChildStdin> = std::sync::OnceLock::new();
    if STARTED.get().is_some() {
        return Ok(());
    }
    host_server()?;
    let dir = tls_dir();
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(
        dir.join("ext.cnf"),
        "[ca]\nbasicConstraints = critical, CA:TRUE\nkeyUsage = critical, keyCertSign, cRLSign\n\
         subjectKeyIdentifier = hash\n\
         [good]\nsubjectAltName = IP:10.0.2.2\nbasicConstraints = CA:FALSE\nextendedKeyUsage = serverAuth\n\
         [wrong]\nsubjectAltName = DNS:wrong.example\nbasicConstraints = CA:FALSE\nextendedKeyUsage = serverAuth\n",
    )
    .map_err(|e| e.to_string())?;
    let openssl = |args: &str| -> Result {
        sh(Command::new("openssl")
            .current_dir(&dir)
            .args(args.split_whitespace())
            .stdout(Stdio::null())
            .stderr(Stdio::null()))
    };
    for ca in ["ca", "otherca"] {
        openssl(&format!(
            "req -x509 -newkey rsa:2048 -nodes -keyout {ca}.key -out {ca}.pem -days 30 \
             -subj /CN=seOS-test-{ca} -config ext.cnf -extensions ca"
        ))?;
    }
    for (name, ca, ext) in [
        ("good", "ca", "good"),
        ("wrong", "ca", "wrong"),
        ("other", "otherca", "good"),
    ] {
        openssl(&format!(
            "req -new -newkey rsa:2048 -nodes -keyout {name}.key -out {name}.csr -subj /CN={name} \
             -config ext.cnf"
        ))?;
        openssl(&format!(
            "x509 -req -in {name}.csr -CA {ca}.pem -CAkey {ca}.key -CAcreateserial -days 30 \
             -out {name}.pem -extfile ext.cnf -extensions {ext}"
        ))?;
    }
    openssl(
        "req -x509 -newkey rsa:2048 -nodes -keyout self.key -out self.pem -days 30 \
         -subj /CN=self -config ext.cnf -extensions good",
    )?;
    let mut child = Command::new("python3")
        .arg(root().join("support/tls-test-server.py"))
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("python3: {e}"))?;
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .map_err(|e| e.to_string())?;
    if !ready.contains("ready") {
        return Err("support/tls-test-server.py did not start".into());
    }
    let _ = STARTED.set(child.stdin.take().unwrap());
    Ok(())
}

/// The M1 demo (`docs/demo/m1-script.md`): steps 2, 4, 6, 7, 8 and 10 of the first release
/// demo, on a normal (not test) build, with a power off and a second boot.
pub(crate) fn m1(platform: Platform) -> Result {
    let first = m1_first_boot();
    let second = [
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("/home/alice> "),
        Step::Send("cat work/keep.txt\r"),
        Step::Expect("saved before power off"),
        Step::Send("sudo shutdown\r"),
        Step::Expect("[sudo] password for alice: "),
        Step::Send("alice-pw\r"),
        Step::Expect("Powering off."),
        Step::Off,
    ];
    match platform {
        Platform::QemuEfi => {
            let disk = image(platform, false, false)?;
            boot_with("m1-first-boot", qemu_efi(&disk), &first)?;
            boot_with("m1-second-boot", qemu_efi(&disk), &second)?;
        }
        Platform::Qemu => {
            let loader = build(Platform::Qemu, false, false)?;
            disk_image(&qemu_disk(), None)?;
            boot("m1-first-boot", &loader, &first)?;
            boot("m1-second-boot", &loader, &second)?;
        }
        Platform::Vbox => {
            vbox_session("m1-first-boot", Some(false), &first)?;
            vbox_session("m1-second-boot", None, &second)?;
        }
    }
    println!("M1 demo: PASS");
    Ok(())
}

pub(crate) fn m1_first_boot() -> Vec<Step<'static>> {
    vec![
        // Step 2: log in; a wrong password is refused.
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
        // Step 4: files, processes, a pipe, redirection.
        Step::Send("mkdir work; cd work\r"),
        Step::Expect("/home/alice/work> "),
        Step::Send("echo hi > a.txt; cp a.txt b.txt; mv b.txt c.txt\r"),
        Step::Expect("> "),
        Step::Send("ls | grep txt\r"),
        Step::Expect("c.txt"),
        Step::Send("cat a.txt\r"),
        Step::Expect("hi"),
        Step::Send("rm c.txt; ls\r"),
        Step::Expect("a.txt"),
        Step::Expect("> "),
        Step::Send("ps\r"),
        Step::Expect("net"),
        Step::Expect("> "),
        Step::Send("counter 100\r"),
        Step::Expect("counter: 2"),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("kill 1\r"),
        Step::Expect("kill: no such process: 1"),
        // Step 6: the network through the NAT.
        Step::Send("ifconfig\r"),
        // VirtualBox's card reports its link only once set up (fixed).
        Step::Expect("eth0: link up"),
        Step::Expect("inet 10.0.2.15/24 (DHCP)"),
        Step::Expect("> "),
        Step::Online("ping -c 5 8.8.8.8\r", "reply from 8.8.8.8"),
        Step::Expect("ping statistics"),
        Step::Expect("> "),
        Step::Online(
            "fetch http://example.com | grep title\r",
            "<title>Example Domain</title>",
        ),
        Step::Expect("> "),
        // Step 7: a program that crashes, one that eats its memory; the system stays.
        Step::Send("crash\r"),
        Step::Expect("killed"),
        Step::Expect("> "),
        Step::Send("hog\r"),
        Step::Expect("hog: out of memory after"),
        Step::Expect("> "),
        Step::Send("echo still alive\r"),
        Step::Expect("still alive"),
        // Step 8: another user's file is refused.
        Step::Send("cat /home/bob/notes.txt\r"),
        Step::Expect("cat: /home/bob/notes.txt: permission denied"),
        // Step 10: write a file, power off (the next boot reads it back).
        Step::Send("echo \"saved before power off\" > keep.txt\r"),
        Step::Expect("> "),
        Step::Send("sudo shutdown\r"),
        Step::Expect("[sudo] password for alice: "),
        Step::Send("alice-pw\r"),
        Step::Expect("Powering off."),
        Step::Off,
    ]
}

/// The target a test drives (its USB keyboard and tablet through the host).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Qemu,
    Vbox,
}

impl Target {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Target::Qemu => "qemu",
            Target::Vbox => "vbox",
        }
    }
}

pub(crate) fn leak(f: impl Fn() -> Result + 'static) -> Step<'static> {
    Step::Do(Box::leak(Box::new(f)))
}

pub(crate) fn pause(ms: u64) -> Step<'static> {
    leak(move || {
        thread::sleep(Duration::from_millis(ms));
        Ok(())
    })
}

/// QEMU's absolute pointer at screen pixel (x, y) of the 1920 x 1080 screen.
pub(crate) fn qemu_at(x: u32, y: u32) -> String {
    format!(
        r#"[{{"type":"abs","data":{{"axis":"x","value":{}}}}},{{"type":"abs","data":{{"axis":"y","value":{}}}}}]"#,
        (x * 32767).div_ceil(1919),
        (y * 32767).div_ceil(1079)
    )
}

pub(crate) fn qemu_button(down: bool) -> String {
    format!(r#"[{{"type":"btn","data":{{"down":{down},"button":"left"}}}}]"#)
}

/// A left click at screen pixel (x, y).
pub(crate) fn click(t: Target, x: u32, y: u32) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => {
                qemu_input(&qemu_at(x, y))?;
                qemu_input(&qemu_button(true))?;
                qemu_input(&qemu_button(false))?;
            }
            Target::Vbox => {
                let (x, y) = (x as i32, y as i32);
                vbox_mouse(x, y, 0, 0)?;
                vbox_mouse(x, y, 0, 1)?;
                vbox_mouse(x, y, 0, 0)?;
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// A left drag through `points` (screen pixels).
pub(crate) fn drag(t: Target, points: &'static [(u32, u32)]) -> Step<'static> {
    leak(move || {
        let (x0, y0) = points[0];
        match t {
            Target::Qemu => {
                qemu_input(&qemu_at(x0, y0))?;
                qemu_input(&qemu_button(true))?;
                for &(x, y) in &points[1..] {
                    qemu_input(&qemu_at(x, y))?;
                    thread::sleep(Duration::from_millis(20));
                }
                qemu_input(&qemu_button(false))?;
            }
            Target::Vbox => {
                vbox_mouse(x0 as i32, y0 as i32, 0, 1)?;
                for &(x, y) in &points[1..] {
                    vbox_mouse(x as i32, y as i32, 0, 1)?;
                }
                let &(x, y) = points.last().unwrap();
                vbox_mouse(x as i32, y as i32, 0, 0)?;
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// QEMU key codes for one character of a test's typing.
pub(crate) fn qcodes(c: char) -> Vec<String> {
    let shifted = |k: &str| vec!["shift".into(), k.into()];
    match c {
        ' ' => vec!["spc".into()],
        '\n' => vec!["ret".into()],
        '-' => vec!["minus".into()],
        '.' => vec!["dot".into()],
        '/' => vec!["slash".into()],
        '>' => shifted("dot"),
        '|' => shifted("backslash"),
        c if c.is_ascii_uppercase() => shifted(&c.to_ascii_lowercase().to_string()),
        c => vec![c.to_string()],
    }
}

/// Types `text` on the USB keyboard ('\n' is Enter).
pub(crate) fn type_text(t: Target, text: &'static str) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => {
                for c in text.chars() {
                    let keys: Vec<String> = qcodes(c)
                        .iter()
                        .map(|k| format!(r#"{{"type":"qcode","data":"{k}"}}"#))
                        .collect();
                    qmp(&format!(
                        r#"{{"execute":"send-key","arguments":{{"keys":[{}]}}}}"#,
                        keys.join(",")
                    ))?;
                    thread::sleep(Duration::from_millis(30));
                }
            }
            Target::Vbox => {
                for (k, part) in text.split('\n').enumerate() {
                    if k > 0 {
                        vbox(&["controlvm", VM, "keyboardputscancode", "1c", "9c"])?;
                    }
                    if !part.is_empty() {
                        vbox(&["controlvm", VM, "keyboardputstring", part])?;
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// A key on the USB keyboard: "end" or "up".
pub(crate) fn key(t: Target, name: &'static str) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => qmp(&format!(
                r#"{{"execute":"send-key","arguments":{{"keys":[{{"type":"qcode","data":"{name}"}}]}}}}"#
            ))?,
            Target::Vbox => {
                let codes: &[&str] = match name {
                    "end" => &["e0", "4f", "e0", "cf"],
                    _ => &["e0", "48", "e0", "c8"],
                };
                let mut args = vec!["controlvm", VM, "keyboardputscancode"];
                args.extend_from_slice(codes);
                vbox(&args)?
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// Ctrl+S on the USB keyboard.
pub(crate) fn ctrl_s(t: Target) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => qmp(
                r#"{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"ctrl"},{"type":"qcode","data":"s"}]}}"#,
            )?,
            Target::Vbox => vbox(&[
                "controlvm",
                VM,
                "keyboardputscancode",
                "1d",
                "1f",
                "9f",
                "9d",
            ])?,
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// Opens menu entry `i` of the desktop (`/etc/apps`: Terminal, Text Editor, File Manager,
/// System Info, Paint): the menu button, then the entry (30 px rows above the taskbar).
pub(crate) fn open_app(t: Target, i: u32) -> Vec<Step<'static>> {
    vec![click(t, 60, 1063), click(t, 100, 905 + 30 * i), pause(700)]
}

/// The serial shell shows what a file holds.
pub(crate) fn check_file(path: &'static str, want: &'static str) -> Vec<Step<'static>> {
    let cmd: &'static str = Box::leak(format!("cat {path}\r").into_boxed_str());
    vec![Step::Poll(cmd, want), Step::Expect("> ")]
}

/// headless builds run `usb` too; keys typed on the VM's USB keyboard reach the
/// console's shell (no screen: `ui` gives them to the console).
pub(crate) fn headless_usb_steps(t: Target) -> Vec<Step<'static>> {
    let mut steps = vec![type_text(t, "id > /tmp/k1\n")];
    steps.extend(check_file("/tmp/k1", "uid=0(root)"));
    steps
}

/// `usb` started again by `svc restart`, then after a crash (`kill`,
/// test builds); each time the keyboard types and the pointer moves again (`point`, read by
/// `input-demo` as `seen`), within 2 s (`check_usb_ready`).
pub(crate) fn usb_restart_steps(
    t: Target,
    point: [Step<'static>; 2],
    seen: [&'static str; 2],
) -> Vec<Step<'static>> {
    let rounds = [
        (
            "svc restart usb\r",
            "usb restarted",
            "id > /tmp/k5\n",
            "/tmp/k5",
        ),
        (
            "kill usb\r",
            "usb started again",
            "id > /tmp/k6\n",
            "/tmp/k6",
        ),
    ];
    let mut steps = Vec::new();
    for ((cmd, done, typed, file), (point, seen)) in
        rounds.into_iter().zip(point.into_iter().zip(seen))
    {
        steps.extend([
            Step::Send(cmd),
            Step::Expect(done),
            Step::Expect("usb: USB keyboard on port"),
            // The prompt came before usb's lines: typing goes on at once.
            Step::Expect("usb: ready in"),
            type_text(t, typed),
        ]);
        steps.extend(check_file(file, "uid=0(root)"));
        steps.extend([
            Step::Send("input-demo 1\r"),
            Step::Expect("input-demo: move the mouse"),
            point,
            Step::Expect(seen),
            Step::Expect("> "),
        ]);
    }
    steps
}

/// Every `usb: ready in N ms` (at boot, and after each restart) is within 2 s.
pub(crate) fn check_usb_ready(out: &str) -> Result {
    let times: Vec<u64> = out
        .split("usb: ready in ")
        .skip(1)
        .filter_map(|r| r.split(' ').next()?.parse().ok())
        .collect();
    let worst = times
        .iter()
        .copied()
        .max()
        .ok_or("no `usb: ready in` line")?;
    println!("METRIC usb_ready_ms={worst} ({} starts)", times.len());
    if worst > 2000 {
        return Err(format!(
            "usb took {worst} ms to be ready (limit 2000): {times:?}"
        ));
    }
    Ok(())
}

/// it on QEMU: typing on the USB keyboard into a Terminal window (key repeat,
/// unplugging), the tablet through QMP; then the desktop (`desktop_steps`).
pub(crate) fn qemu_usb_steps() -> Vec<Step<'static>> {
    let t = Target::Qemu;
    let mut steps = open_app(t, 0);
    steps.push(type_text(t, "id > /tmp/k1\n"));
    steps.extend(check_file("/tmp/k1", "uid=0(root)"));
    // Held 800 ms: the first repeat after 500 ms, then 30 a second.
    steps.extend([
        type_text(t, "echo Usb-"),
        leak(|| qmp(r#"{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"a"}],"hold-time":800}}"#)),
        // The key is still held: type on once it is up.
        pause(1200),
        type_text(t, " > /tmp/k2\n"),
    ]);
    steps.extend(check_file("/tmp/k2", "Usb-aaaaa"));
    // unplug the keyboard and plug it back; it works again.
    steps.extend([
        monitor("device_del kbd"),
        Step::Expect("usb: USB device on port 5 unplugged"),
        monitor("device_add usb-kbd,id=kbd"),
        Step::Expect("usb: USB keyboard on port"),
        Step::Expect("every 8 ms)"),
        type_text(t, "id > /tmp/k3\n"),
    ]);
    steps.extend(check_file("/tmp/k3", "uid=0(root)"));
    // Absolute motion through QMP (0..32767 per axis), scaled by `ui` to the 1920 x 1080
    // screen: 16384 -> 959, 8192 -> 269. Then a click and a scroll at the same place.
    steps.extend([
        Step::Send("input-demo 4\r"),
        Step::Expect("input-demo: move the mouse"),
        input(r#"[{"type":"abs","data":{"axis":"x","value":16384}},{"type":"abs","data":{"axis":"y","value":8192}}]"#),
        Step::Expect("mouse x=959 y=269 buttons=0 wheel=0"),
        monitor("mouse_button 1"),
        monitor("mouse_button 0"),
        Step::Expect("x=959 y=269 buttons=1"),
        Step::Expect("x=959 y=269 buttons=0"),
        input(r#"[{"type":"btn","data":{"down":true,"button":"wheel-up"}},{"type":"btn","data":{"down":false,"button":"wheel-up"}}]"#),
        Step::Expect("x=959 y=269 buttons=0 wheel=1"),
        Step::Expect("> "),
    ]);
    // 16384 * 1919 / 32767 = 959; 8192 -> 479 and 269; 24576 -> 1439 and 809.
    steps.extend(usb_restart_steps(
        t,
        [
            input(r#"[{"type":"abs","data":{"axis":"x","value":8192}},{"type":"abs","data":{"axis":"y","value":16384}}]"#),
            input(r#"[{"type":"abs","data":{"axis":"x","value":24576}},{"type":"abs","data":{"axis":"y","value":24576}}]"#),
        ],
        ["x=479 y=539", "x=1439 y=809"],
    ));
    let at = |x: u32, y: u32| -> &'static str { Box::leak(qemu_at(x, y).into_boxed_str()) };
    let stroke = vec![
        input(at(760, 440)),
        input(r#"[{"type":"btn","data":{"down":true,"button":"left"}}]"#),
        input(at(860, 490)),
        input(at(960, 590)),
        input(at(1160, 640)),
        input(r#"[{"type":"btn","data":{"down":false,"button":"left"}}]"#),
    ];
    steps.extend(desktop_steps(t, stroke));
    steps
}

/// earlier on either target, logged in as root with a Terminal window open:
/// the screen with `paint-demo` (drawn on with `stroke`, (760, 440) to (1160, 640)); the
/// Text Editor saving a file; File Manager and System Info opened (RAM measured with the
/// four windows); a program that ignores closing ended from its window; logging out and
/// in again. Screens are compared with `tests/screens`.
pub(crate) fn desktop_steps(t: Target, stroke: Vec<Step<'static>>) -> Vec<Step<'static>> {
    let p = t.name();
    let mut steps = vec![
        screen(p, "terminal"),
        Step::Send("paint-demo\r"),
        Step::Expect("paint-demo: ready (600 x 400)"),
    ];
    steps.extend(stroke);
    steps.extend([
        Step::Expect("paint-demo: stroke of"),
        screen(p, "paint"),
        Step::Send("\x03"),
        Step::Expect("> "),
    ]);
    // write and save a file in the Text Editor (Ctrl+S asks for its name).
    steps.extend(open_app(t, 1));
    steps.extend([
        type_text(t, "xin chao seOS\n"),
        ctrl_s(t),
        type_text(t, "ghichu.txt\n"),
    ]);
    steps.extend(check_file("/root/ghichu.txt", "xin chao seOS"));
    steps.extend(open_app(t, 2));
    steps.push(screen(p, "files"));
    // The the demo: `hang` never reads its events (fourth window, at (200, 168)); System
    // Info (fifth, at (240, 204)) ends it: the last row but one (rows by pid; System Info is
    // the newest), then its button.
    // README budget: Terminal, Editor and File Manager open, ≤ 64 MB used. (Before `hang`,
    // which keeps the serial shell waiting.)
    steps.extend([
        Step::Send("echo DESKTOP_RAM; free\r"),
        Step::Expect("DESKTOP_RAM"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
        Step::Send("hang\r"),
        pause(1000),
    ]);
    steps.extend(open_app(t, 3));
    // With 5 windows, dragging one draws at 60 frames a second or better (`window_move_us`,
    // checked by `check_window_moves`): System Info around the screen and back.
    const AROUND: &[(u32, u32)] = &[
        (500, 190),
        (700, 300),
        (900, 450),
        (1100, 600),
        (800, 400),
        (500, 190),
    ];
    steps.extend([
        drag(t, AROUND),
        key(t, "end"),
        key(t, "up"),
        click(t, 868, 717),
        Step::Expect("> "),
    ]);
    // a program that ignores closing: × asks, 3 s later × ends it. Placed like
    // System Info (four windows before it), its × is at (525, 190).
    steps.extend([
        Step::Send("hang\r"),
        pause(1000),
        click(t, 525, 190),
        pause(3500),
        click(t, 525, 190),
        Step::Expect("> "),
    ]);
    // a WebAssembly module in a Terminal window (what File Manager does with a
    // `.wasm` file): its output and exit code stay in view. The screen is kept, not compared.
    steps.extend([
        Step::Send("terminal run /usr/share/wasm/hello.wasm desktop &\r"),
        Step::Expect("> "),
        pause(1500),
        snapshot(t, "wasm-terminal"),
    ]);
    // log out from the taskbar; everything of the session ends; log in again.
    steps.extend([
        click(t, 1870, 1063),
        click(t, 1750, 965),
        Step::Expect("login: "),
        // The login screen, kept for the user guide (`docs/user-guide/images/login.png`).
        pause(800),
        snapshot(t, "login"),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
    ]);
    steps
}

/// every step of the window drags in the log drew within a 60 fps frame.
pub(crate) fn check_window_moves(out: &str) -> Result {
    let moves: Vec<u64> = metrics(out)
        .into_iter()
        .filter(|(k, _)| k == "window_move_us")
        .map(|(_, v)| v)
        .collect();
    let worst = *moves.iter().max().ok_or("no window_move_us in the log")?;
    println!(
        "METRIC window_move_max_us={worst} ({} moves, budget 16666)",
        moves.len()
    );
    if worst > 16_666 {
        return Err(format!(
            "moving a window took {worst} us: under 60 frames a second"
        ));
    }
    Ok(())
}

/// README budget: RAM used with Terminal, Editor and File Manager open, at most 64 MB.
pub(crate) fn check_desktop_ram(out: &str) -> Result {
    let bytes = desktop_ram(out).ok_or("no DESKTOP_RAM measurement in the log")?;
    println!("METRIC desktop_ram_bytes={bytes} (budget 64 MiB)");
    if bytes > 64 << 20 {
        return Err(format!(
            "{} KiB used with the desktop: over 64 MiB",
            bytes >> 10
        ));
    }
    Ok(())
}

/// The RAM used with the desktop's windows open (`DESKTOP_RAM`, then `free`), in bytes.
pub(crate) fn desktop_ram(out: &str) -> Option<u64> {
    free_after(out, "DESKTOP_RAM").map(|(used, _)| used << 10)
}

/// `free`'s used and free KiB after the line `mark` (printed by `echo mark; free`).
pub(crate) fn free_after(out: &str, mark: &str) -> Option<(u64, u64)> {
    let after = &out[out
        .find(&format!("{mark}\r\n"))
        .or_else(|| out.find(&format!("{mark}\n")))?..];
    let line = after.lines().find(|l| l.contains("KiB"))?;
    let n: Vec<u64> = line
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    Some((*n.get(1)?, *n.get(2)?))
}

/// it on VirtualBox: typing into a Terminal window through the VM's USB keyboard
/// (`VBoxManage`), the tablet through VirtualBox's own mouse API; then the desktop.
pub(crate) fn vbox_usb_steps() -> Vec<Step<'static>> {
    let t = Target::Vbox;
    let mut steps = open_app(t, 0);
    steps.push(type_text(t, "id > /tmp/k1\n"));
    steps.extend(check_file("/tmp/k1", "uid=0(root)"));
    // In pixels of the 1920 x 1080 screen (both scalings round down: 319, 239).
    steps.extend([
        Step::Send("input-demo 4\r"),
        Step::Expect("input-demo: move the mouse"),
        pointer(320, 240, 0, 0),
        Step::Expect("x=319 y=239 buttons=0 wheel=0"),
        pointer(320, 240, 0, 1),
        Step::Expect("x=319 y=239 buttons=1"),
        pointer(320, 240, 0, 0),
        Step::Expect("x=319 y=239 buttons=0"),
        pointer(320, 240, -1, 0),
        Step::Expect("x=319 y=239 buttons=0 wheel=1"),
        Step::Expect("> "),
    ]);
    steps.extend(usb_restart_steps(
        t,
        [pointer(640, 480, 0, 0), pointer(960, 540, 0, 0)],
        // VirtualBox's own scaling to the tablet's range moves the point by a pixel or two
        // (640, 480 -> 638, 478): any event shows the pointer works again.
        ["mouse x=", "mouse x="],
    ));
    let stroke = vec![
        pointer(760, 440, 0, 0),
        pointer(760, 440, 0, 1),
        pointer(860, 490, 0, 1),
        pointer(960, 590, 0, 1),
        pointer(1160, 640, 0, 1),
        pointer(1160, 640, 0, 0),
    ];
    steps.extend(desktop_steps(t, stroke));
    steps
}

/// A step that sends one VirtualBox pointer event (`vbox_mouse`).
pub(crate) fn pointer(x: i32, y: i32, dz: i32, buttons: u32) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || vbox_mouse(x, y, dz, buttons))))
}

/// Sends one absolute pointer event to the running VM. `VBoxManage` has no mouse command, so
/// this goes through the Python API that ships inside VirtualBox (`IMouse`): no new host tool.
/// `x`, `y` are pixels of the VM's screen; `dz` > 0 turns the wheel towards the user.
pub(crate) fn vbox_mouse(x: i32, y: i32, dz: i32, buttons: u32) -> Result {
    // No console: the VM already powered off (a press on "Shut down" ends it before the release).
    vbox_python(&format!(
        "if s.console: s.console.mouse.putMouseEventAbsolute({x}, {y}, {dz}, 0, {buttons})"
    ))
}

/// Runs `code` (with the VM's session in `s`, the manager in `m`) through the Python API that
/// ships inside VirtualBox: no new host tool.
pub(crate) fn vbox_python(code: &str) -> Result {
    // shortcut: VirtualBox's macOS install path; read it from `VBoxManage` if Linux hosts come.
    let app = "/Applications/VirtualBox.app/Contents/MacOS";
    let code = code.replace('\n', "\n    ");
    let script = format!(
        "from vboxapi import VirtualBoxManager\n\
         m = VirtualBoxManager(None, None)\n\
         s = m.getSessionObject()\n\
         m.getVirtualBox().findMachine('{VM}').lockMachine(s, m.constants.LockType_Shared)\n\
         try:\n    {code}\n\
         finally:\n    s.unlockMachine()\n"
    );
    sh(Command::new(root().join(".venv/bin/python3"))
        .args(["-c", &script])
        .env("VBOX_INSTALL_PATH", app)
        .env("VBOX_PROGRAM_PATH", format!("{app}/"))
        .env("VBOX_SDK_PATH", format!("{app}/sdk/"))
        .env(
            "PYTHONPATH",
            format!("{app}/sdk/installer/python/vboxapi/src:{app}/sdk/bindings/xpcom/python:{app}"),
        ))
}

/// The VM's screen as a binary PPM file (VirtualBox's own screenshot of the ramfb).
pub(crate) fn vbox_screenshot(path: &Path) -> Result {
    vbox_python(&format!(
        "d = s.console.display\n\
         w, h, _, _, _, _ = d.getScreenResolution(0)\n\
         px = bytes(d.takeScreenShotToArray(0, w, h, m.constants.BitmapFormat_BGR0))\n\
         rgb = bytearray(w * h * 3)\n\
         rgb[0::3], rgb[1::3], rgb[2::3] = px[2::4], px[1::4], px[0::4]\n\
         open('{}', 'wb').write(b'P6\\n%d %d\\n255\\n' % (w, h) + rgb)",
        path.display()
    ))
}

/// Share of pixels that may differ from the reference screen (the pointer is 0.02 %).
pub(crate) const SCREEN_TOLERANCE: f64 = 0.001;

/// A step comparing the screen with `tests/screens/<platform>-<name>.ppm.gz`.
/// `SEOS_BLESS=1` writes the reference from this run instead.
/// The screen saved as `<platform>-<name>.ppm` in the run's logs, for a look; not compared.
pub(crate) fn snapshot(t: Target, name: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || {
        let shot = log_dir().join(format!("{}-{name}.ppm", t.name()));
        if t == Target::Vbox {
            vbox_screenshot(&shot)
        } else {
            qmp(&format!(
                r#"{{"execute":"screendump","arguments":{{"filename":"{}","format":"ppm"}}}}"#,
                shot.display()
            ))
        }
    })))
}

pub(crate) fn screen(platform: &'static str, name: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || check_screen(platform, name))))
}

pub(crate) fn check_screen(platform: &str, name: &str) -> Result {
    // The guest draws just after printing what the test waited for.
    std::thread::sleep(Duration::from_millis(300));
    fs::create_dir_all(log_dir()).map_err(|e| e.to_string())?;
    let shot = log_dir().join(format!("{platform}-{name}.ppm"));
    if platform == "vbox" {
        vbox_screenshot(&shot)?;
    } else {
        qmp(&format!(
            r#"{{"execute":"screendump","arguments":{{"filename":"{}","format":"ppm"}}}}"#,
            shot.display()
        ))?;
    }
    let reference = root()
        .join("tests/screens")
        .join(format!("{platform}-{name}.ppm.gz"));
    if env::var_os("SEOS_BLESS").is_some() {
        fs::create_dir_all(reference.parent().unwrap()).map_err(|e| e.to_string())?;
        let gz = Command::new("gzip").args(["-9", "-c"]).arg(&shot).output();
        let gz = gz.map_err(|e| format!("gzip: {e}"))?.stdout;
        fs::write(&reference, gz).map_err(|e| e.to_string())?;
        println!(
            "screen {name}: reference written to {}",
            reference.display()
        );
        return Ok(());
    }
    let want = Command::new("gzip").arg("-dc").arg(&reference).output();
    let want = match want {
        Ok(o) if o.status.success() => o.stdout,
        _ => {
            return Err(format!(
                "no reference screen {}: look at {} and run again with SEOS_BLESS=1",
                reference.display(),
                shot.display()
            ));
        }
    };
    let got = fs::read(&shot).map_err(|e| format!("{}: {e}", shot.display()))?;
    let (diff, total) = ppm_diff(&want, &got)?;
    println!("screen {name}: {diff} of {total} pixels differ from the reference");
    if diff as f64 > total as f64 * SCREEN_TOLERANCE {
        return Err(format!(
            "screen {name}: {diff} pixels differ from {} (see {})",
            reference.display(),
            shot.display()
        ));
    }
    Ok(())
}

/// Pixels that differ (any channel by more than 32) between two binary PPM images of the same
/// size, and the pixel count.
pub(crate) fn ppm_diff(a: &[u8], b: &[u8]) -> Result<(usize, usize)> {
    fn parse(p: &[u8]) -> Option<(usize, usize, &[u8])> {
        let mut fields = Vec::new();
        let mut i = 0;
        while fields.len() < 4 {
            while p.get(i)?.is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while !p.get(i)?.is_ascii_whitespace() {
                i += 1;
            }
            fields.push(std::str::from_utf8(&p[start..i]).ok()?);
        }
        let (w, h) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
        let px = p.get(i + 1..i + 1 + w * h * 3)?;
        (fields[0] == "P6" && fields[3] == "255").then_some((w, h, px))
    }
    let (Some((wa, ha, pa)), Some((wb, hb, pb))) = (parse(a), parse(b)) else {
        return Err("not a binary PPM image".into());
    };
    if (wa, ha) != (wb, hb) {
        return Err(format!("screen is {wb} x {hb}, the reference {wa} x {ha}"));
    }
    let diff = pa
        .chunks(3)
        .zip(pb.chunks(3))
        .filter(|(x, y)| x.iter().zip(y.iter()).any(|(c, d)| c.abs_diff(*d) > 32))
        .count();
    Ok((diff, wa * ha))
}

pub(crate) fn httpd_check() -> Result {
    host_get("Hello from seOS")
}

/// `GET /` from the guest's web server through the host's port 8080 (QEMU's hostfwd,
/// VirtualBox's NAT port forwarding); the page must contain `want`.
pub(crate) fn host_get(want: &str) -> Result {
    use std::io::{Read, Write};
    let mut s =
        std::net::TcpStream::connect("127.0.0.1:8080").map_err(|e| format!("port 8080: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .map_err(|e| e.to_string())?;
    let mut page = String::new();
    s.read_to_string(&mut page).map_err(|e| e.to_string())?;
    if page.starts_with("HTTP/1.1 200") && page.contains(want) {
        println!("host fetched the guest's web page through port 8080");
        Ok(())
    } else {
        Err(format!("http://localhost:8080/ answered {page:?}"))
    }
}

/// 10 KB of junk for the shell: control bytes, stray escapes, printable text; no Enter, and no
/// Ctrl+A (QEMU's monitor escape) or Ctrl+C.
pub(crate) fn junk_input() -> String {
    let mut x: u32 = 1;
    (0..10_000)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            ((x >> 16) % 128) as u8 as char
        })
        .filter(|c| !matches!(c, '\r' | '\n' | '\x01' | '\x03'))
        .collect()
}

/// 1,000 characters typed as ten lines, then `end` (none may be lost).
pub(crate) fn typed_input() -> String {
    let line: String = ('a'..='z').cycle().take(100).collect();
    format!("{}end\r", format!("{line}\r").repeat(10))
}

/// The boot test and the demo, driven through the shell with console input (the same
/// on QEMU and VirtualBox). Ends by powering the machine off from the shell.
pub(crate) fn demo_steps<'a>(
    typed: &'a str,
    junk: &'a str,
    usb: Vec<Step<'a>>,
    ipv6: Vec<Step<'a>>,
    qemu_net: Vec<Step<'a>>,
) -> Vec<Step<'a>> {
    let mut steps = vec![
        Step::Expect("Hello from Rust root task"),
        Step::Expect("RESOURCE SELFTEST: PASS"),
        Step::Expect("NVME SELFTEST: PASS"),
        Step::Expect("PROCESS TESTS: PASS"),
        Step::Expect("INIT READY"),
        Step::Expect("METRIC prompt_us="),
        // the first login of root must choose a new password.
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("You must choose a new password."),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Password changed."),
        Step::Expect("/root> "),
        Step::Send("cd /\r"),
        Step::Expect("/> "),
        // built-ins, programs, Ctrl+C, completion, history, `$?`.
        Step::Send("help\r"),
        Step::Expect("Programs in /bin"),
        Step::Send("counter 3\r"),
        Step::Expect("counter: 3"),
        Step::Expect("> "),
        Step::Send("counter 100\r"),
        Step::Expect("counter: 2"),
        Step::Send("\x03"),
        Step::Expect("^C"),
        Step::Expect("> "),
        Step::Send("echo status $?\r"),
        Step::Expect("status 130"),
        // Keys typed before the shell's prompt would land in the ending program's line mode.
        Step::Expect("> "),
        Step::Send("cou\t"),
        Step::Expect("counter"),
        Step::Send(" 1\r"),
        Step::Expect("counter: 1"),
        Step::Expect("> "),
        Step::Send("\x1b[A\r"),
        Step::Expect("counter: 1"),
        Step::Expect("> "),
        Step::Send("ps\r"),
        Step::Expect("server"),
        Step::Expect("shell"),
        Step::Send("kill 99999\r"),
        Step::Expect("kill: no such process: 99999"),
        Step::Send("free\r"),
        Step::Expect(" KiB"),
        // the running system's version (the slot's programs').
        Step::Send("uname\r"),
        Step::Expect("seOS "),
        Step::Expect(" seL4 17.0.0 aarch64"),
        Step::Send("uptime\r"),
        Step::Expect("up 0h"),
        Step::Send("date\r"),
        Step::Expect(" UTC"),
        Step::Send("xyz\r"),
        Step::Expect("command not found: xyz"),
        // PCIe bus 0 enumerated by devices; both VMs have an NVMe disk (        // or an SD card, `--sd`).
        Step::Send("lspci\r"),
        Step::Expect(if sd() { "SD host" } else { "NVMe" }),
        // which mechanism confines DMA.
        Step::Expect("DMA: confined by dmaguard"),
        Step::Expect("> "),
        // Garbage must not hurt the shell: unknown escapes, control bytes, an open quote.
        Step::Send("\x1b[99~\x1b[Z\x1bOQ\x02\x07\x7f\x7f\"unclosed\r"),
        Step::Expect("unterminated quote"),
        // 10 KB of junk, then Ctrl+C (twice: a stray ESC may swallow the first) cancels the line.
        Step::Send(junk),
        Step::Do(&|| {
            thread::sleep(Duration::from_secs(2));
            Ok(())
        }),
        Step::Send("\x03\x03echo still alive\r"),
        Step::Expect("still alive"),
        // a crashing program is removed; the shell carries on.
        Step::Send("crash\r"),
        Step::Expect("(crash): data access fault"),
        Step::Expect("> "),
        // console input to the foreground program, sleep, wall clock, spawn/wait.
        Step::Send("greet\r"),
        Step::Expect("What is your name?"),
        Step::Send("Alice\r"),
        Step::Expect("Hello, Alice!"),
        Step::Expect("Time now:"),
        Step::Expect("> "),
        Step::Send("typing\r"),
        Step::Expect("Type, then a line with: end"),
        Step::Send(typed),
        Step::Expect("typed 1000 chars"),
        Step::Expect("> "),
        Step::Send("parent\r"),
        Step::Expect("parent: child"),
        Step::Expect("> "),
        // files on the disk (ext2) and in /tmp (RAM); the prompt shows the directory.
        Step::Send("mkdir docs\r"),
        Step::Send("cd docs\r"),
        Step::Expect("/docs> "),
        Step::Send("echo \"xin chao\" > note.txt\r"),
        Step::Send("ls -l\r"),
        Step::Expect("note.txt"),
        Step::Send("cat note.txt\r"),
        Step::Expect("xin chao"),
        Step::Send("cp note.txt copy.txt\r"),
        Step::Send("mv copy.txt renamed.txt\r"),
        Step::Send("touch empty\r"),
        Step::Send("ls\r"),
        Step::Expect("renamed.txt"),
        Step::Send("rm renamed.txt empty\r"),
        Step::Send("cd ..\r"),
        Step::Expect("/> "),
        Step::Send("echo temp >> /tmp/t.txt\r"),
        Step::Send("cat /tmp/t.txt\r"),
        Step::Expect("temp"),
        Step::Send("rm docs\r"),
        Step::Expect("rm: docs: is a directory"),
        Step::Send("cat /nosuch\r"),
        Step::Expect("cat: /nosuch: no such file or directory"),
        Step::Send("df\r"),
        Step::Expect("MOUNTED ON"),
        // The whole table first: typing on at once put the next command's echo inside it
        // (headless builds).
        Step::Expect("> "),
        // A crash of fs: init starts it again and reconnects the shell.
        Step::Send("sync\r"),
        Step::Send("fscrash\r"),
        Step::Expect("fs started again"),
        // ADR-52: the system partition has a journal.
        Step::Expect("fs: / is ext3"),
        Step::Send("cat /docs/note.txt\r"),
        Step::Expect("xin chao"),
        Step::Expect("> "),
        // ADR-48: the disk's driver crashes during a write and a read; blk starts
        // again and sends what was in progress again, unseen by the program.
        Step::Send("blkcrash\r"),
        Step::Expect("blk: started again"),
        Step::Expect("blkcrash: 10 MiB written and read back through 2 blk crashes: ok"),
        Step::Expect("> "),
        // the editor, pipes, redirections, environment, programs from the disk.
        Step::Send("edit /home/hello.txt\r"),
        Step::Expect("^S Save"),
        Step::Send("xin chao ban\rch\u{e0}o bu\u{1ed5}i s\u{e1}ng"),
        Step::Send("\x13"),
        Step::Expect("Saved 2 lines"),
        Step::Send("\x11"),
        Step::Expect("> "),
        Step::Send("cat /home/hello.txt | grep chao | wc -l\r"),
        Step::Expect("\n1"),
        // /bin/aot sorts first, so `cat` comes fourth (aot, bench, capture, cat).
        Step::Send("ls /bin | sort > /home/apps.txt && head -n 5 /home/apps.txt\r"),
        Step::Expect("cat"),
        Step::Send("wc -l < /home/hello.txt\r"),
        Step::Expect("\n2"),
        Step::Send("cat /nope 2> /home/err.txt; cat /home/err.txt\r"),
        Step::Expect("cat: /nope: no such file or directory"),
        Step::Send("false || echo fallback && echo chained\r"),
        Step::Expect("fallback"),
        Step::Expect("chained"),
        Step::Send("export GREETING=xin; env | grep GREETING; echo $GREETING-$?\r"),
        Step::Expect("GREETING=xin"),
        Step::Expect("xin-0"),
        Step::Send("which ls; find /home -name \"*.txt\"\r"),
        Step::Expect("/bin/ls"),
        Step::Expect("/home/apps.txt"),
        // ADR-62: `/bin` is the read-only system slot's; the machine's own programs
        // go to `/usr/local/bin` (on the data partition, in `PATH`).
        Step::Send("cp /home/sample /usr/local/bin/hi && hi one\r"),
        Step::Expect("Hello from hi"),
        Step::Expect("argument 1: one"),
        Step::Send("cd /home; ./sample; cd /\r"),
        Step::Expect("Hello from ./sample"),
        Step::Send("echo text > /home/notprog; /home/notprog\r"),
        Step::Expect("/home/notprog: permission denied"),
        Step::Send("chmod 755 /home/notprog; /home/notprog\r"),
        Step::Expect("/home/notprog: not a valid program"),
        Step::Send("pipebench\r"),
        Step::Expect("pipebench: done"),
        // accounts and permissions. `exit` ends the session: back to the login screen.
        Step::Send("exit\r"),
        Step::Expect("login: "),
        Step::Send("nobody\r"),
        Step::Expect("Password: "),
        Step::Send("x\r"),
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
        Step::Send("id; echo top secret > secret.txt; chmod 600 secret.txt; ls -l\r"),
        Step::Expect("uid=1000(alice) gid=100(users)"),
        Step::Expect("-rw------- alice    users"),
        // ADR-49: USB pipes are root's only.
        Step::Send("usbtest\r"),
        Step::Expect("usbtest: connect: NotPermitted"),
        Step::Send("cat /etc/users\r"),
        Step::Expect("cat: /etc/users: permission denied"),
        Step::Send("sudo whoami\r"),
        Step::Expect("[sudo] password for alice: "),
        Step::Send("alice-pw\r"),
        Step::Expect("root"),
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
        Step::Send("cat /home/alice/secret.txt\r"),
        Step::Expect("cat: /home/alice/secret.txt: permission denied"),
        Step::Send("rm /home/alice/secret.txt; touch /bin/evil\r"),
        Step::Expect("rm: /home/alice/secret.txt: permission denied"),
        Step::Expect("touch: /bin/evil: permission denied"),
        Step::Send("sudo ls\r"),
        Step::Expect("sudo: bob is not allowed to run commands as root"),
        Step::Send("sectest\r"),
        Step::Expect("SECURITY TESTS: PASS"),
        Step::Send("svc restart fs; logs\r"),
        Step::Expect("svc: permission denied (root only)"),
        Step::Expect("/var/log/system.log: permission denied"),
        Step::Send("exit\r"),
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        Step::Send("cat /home/alice/secret.txt\r"),
        Step::Expect("top secret"),
        // restart the file system service; files stay readable. Its log says so.
        Step::Send("svc list\r"),
        Step::Expect("fs         running"),
        Step::Send("svc restart fs\r"),
        Step::Expect("fs restarted"),
        Step::Send("cat /home/alice/secret.txt\r"),
        Step::Expect("top secret"),
        // The other services start again too: time and the console keep working.
        Step::Send("svc restart devices; sleep 1; echo slept\r"),
        Step::Expect("devices restarted"),
        Step::Expect("slept"),
        Step::Send("svc restart ui\r"),
        Step::Expect("ui restarted"),
        Step::Send("echo console back\r"),
        Step::Expect("console back"),
        Step::Send("logs | grep svc:\r"),
        Step::Expect("svc: restarting fs (asked by pid"),
        // the network, as root (it; the maintainer allows the real Internet).
        Step::Send("ifconfig\r"),
        Step::Expect("inet 10.0.2.15/24 (DHCP)"),
        Step::Send("ping -c 3 10.0.2.2\r"),
        Step::Expect("reply from 10.0.2.2: seq=1"),
        Step::Expect("3 sent, 3 received"),
        // ping reads the keyboard (for Ctrl+C) until it ends: wait for the prompt.
        Step::Expect("> "),
        // the card's driver crashes; init starts it again at once (on VirtualBox,
        // a card left with frames unread held its shared line up and svcmgr never ran).
        // init logs the restart before it answers the kill.
        Step::Send("kill nic; echo kill-code=$?\r"),
        Step::Expect("nic0 started again"),
        Step::Expect("kill-code=0"),
        Step::Send("ping -c 3 10.0.2.2\r"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("> "),
        // ADR-51: the "bad driver". nic0 asks its card to send from a page of
        // init's: dmaguard refuses, init ends nic0 and starts it again, the page is unchanged,
        // and the network works again.
        Step::Send("dmatest\r"),
        Step::Expect("DMA request refused"),
        Step::Expect("nic0 started again"),
        Step::Expect("dmatest: PASS"),
        Step::Expect("> "),
        // the disk's and the USB controller's drivers too. blk sends the requests
        // in progress again; usb finds its devices again.
        Step::Send("dmatest blk\r"),
        Step::Expect("DMA request refused"),
        Step::Expect("blk started again"),
        Step::Expect("dmatest: PASS"),
        Step::Expect("> "),
        Step::Send("dmatest usb\r"),
        Step::Expect("DMA request refused"),
        Step::Expect("usb started again"),
        Step::Expect("dmatest: PASS"),
        Step::Expect("> "),
        Step::Send("SMMU_STEPS"),
        // ADR-63: update bundles are checked before a byte is written.
        Step::Send("update verify /usr/local/share/update-tests/good.upd\r"),
        // The same steps on QEMU (`qemu`) and VirtualBox (`vbox`): the machine is the disk's.
        Step::Expect("seOS 999.0.1-test for "),
        Step::Expect(", signed and whole"),
        Step::Send("update verify /usr/local/share/update-tests/bad.upd\r"),
        Step::Expect("refused: its contents are not what it signed"),
        // a signed bundle of an older release is refused, nothing written.
        Step::Send("update apply /usr/local/share/update-tests/old.upd\r"),
        Step::Expect("refused: seOS 0.0.1 is older than the running"),
        // a bundle for another kind of machine, even if asked to downgrade.
        Step::Send("update apply --downgrade /usr/local/share/update-tests/foreign.upd\r"),
        Step::Expect("refused: a bundle for "),
        Step::Expect("; this machine is "),
        Step::Send("update verify /usr/local/share/update-tests/untrusted.upd\r"),
        Step::Expect("refused: signed with a key this system does not trust"),
        Step::Expect("> "),
        // dmaguard itself crashes: it starts again, every driver it guarded starts
        // again with a new window, and the network and the disk work (chaos found init waiting
        // on the new dmaguard while it called init).
        Step::Send("kill dmaguard; sleep 2; ping -c 1 10.0.2.2; cat /etc/fs\r"),
        Step::Expect("dmaguard started again"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("cache_kib="),
        Step::Expect("> "),
        Step::Send("ping -c 3 10.0.2.2\r"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("> "),
        Step::Online("ping -c 6 8.8.8.8\r", "reply from 8.8.8.8"),
        Step::Expect("ping statistics"),
        Step::Expect("> "),
        Step::Online(
            "fetch -o /tmp/example.html http://example.com\r",
            "fetch: HTTP/1.1 200 OK",
        ),
        Step::Send("grep title /tmp/example.html\r"),
        Step::Expect("<title>Example Domain</title>"),
        // the clock from SNTP, and HTTPS.
        Step::Send("HTTPS_STEPS"),
        // diagnostics and fetch like curl.
        Step::Send("DIAG_STEPS"),
        // the firewall, HTTPS server and daemons.
        Step::Send("FW_STEPS"),
        // sshd.
        Step::Send("SSH_STEPS"),
        // SFTP and ssh-keygen.
        Step::Send("SFTP_STEPS"),
        // poll, loopback, the socket API (nettest), and nc both ways with the host.
        Step::Send("nettest\r"),
        Step::Expect("LISTEN"),
        Step::Expect("0.0.0.0:5555"),
        Step::Expect("nettest: PASS"),
        // a web server in the background, fetched through loopback.
        Step::Send("httpd 8000 &\r"),
        Step::Expect("serving /var/www on port 8000"),
        // The status goes to stderr, the page through the pipe: either may come first.
        Step::Send("fetch http://localhost:8000/ | grep Hello\r"),
        Step::Expect("Hello from seOS"),
        Step::Send("IPV6_STEPS"),
        Step::Send("QEMU_NET_STEPS"),
        Step::Send("echo hello-from-seos | nc 10.0.2.2 18090\r"),
        Step::Expect("hello-from-host: hello-from-seos"),
        Step::Send("nc -l 80\r"),
        Step::Do(&nc_from_host),
        Step::Expect("ping-from-host"),
        Step::Expect("> "),
        Step::Send("netbench\r"),
        Step::Expect("netbench: "),
        Step::Send("netcrash\r"),
        Step::Expect("netcrash: the open connection got an error (Closed)"),
        Step::Expect("netcrash: network back after"),
        Step::Send("httpd 80\r"),
        Step::Expect("httpd: serving /var/www on port 80"),
        Step::Do(&httpd_check),
        Step::Expect(" GET / 200"),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("USB_STEPS"),
        Step::Send("logs | grep nobody; logs | grep sudo:\r"),
        Step::Expect("login: failed for \"nobody\""),
        Step::Expect("sudo: alice runs whoami"),
        Step::Expect("sudo: bob refused (not in admin): ls"),
        Step::Expect("> "),
        // The machine restarts and boots to the shell again.
        Step::Send("reboot\r"),
        Step::Expect("Restarting."),
        Step::Expect("Hello from Rust root task"),
        Step::Expect("INIT READY"),
        // The new password survived the restart, as did the file; /tmp did not.
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        Step::Send("cat /docs/note.txt\r"),
        Step::Expect("xin chao"),
        Step::Send("cat /tmp/t.txt\r"),
        Step::Expect("no such file or directory"),
        // svcmgr runs the WebAssembly daemon set before the reboot; when it traps,
        // svcmgr starts it again and it counts on.
        Step::Send("sleep 3; cat /var/lib/beat/count\r"),
        Step::Expect("beats "),
        Step::Expect("> "),
        Step::Send("echo x > /var/lib/beat/crash\r"),
        Step::Expect("svcmgr: beat ended"),
        Step::Expect("starting it again"),
        Step::Send("sleep 3; cat /var/lib/beat/count; svc list | grep beat\r"),
        Step::Expect("beats "),
        Step::Expect("beat "),
        Step::Expect("> "),
        Step::Send("shutdown\r"),
        Step::Expect("Powering off."),
        Step::Off,
    ];
    // the USB keyboard and tablet, as each target can drive them.
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("USB_STEPS")))
        .unwrap();
    steps.splice(at..=at, usb);
    // ADR-59, `--iommu`: dmaguard lets blk's bad NVMe command through on purpose;
    // the SMMU must stop the disk controller, the page stay as it was, and blk start again.
    // NVMe only: the SD driver's bad request starts no transfer for the SMMU to stop.
    let smmu = if IOMMU.load(Ordering::Relaxed) && !sd() {
        vec![
            Step::Send("dmatest smmu\r"),
            Step::Expect("the SMMU blocked it"),
            Step::Expect("blk started again"),
            Step::Expect("dmatest: PASS"),
            Step::Expect("> "),
        ]
    } else {
        Vec::new()
    };
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("SMMU_STEPS")))
        .unwrap();
    steps.splice(at..=at, smmu);
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("HTTPS_STEPS")))
        .unwrap();
    steps.splice(at..=at, https_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("DIAG_STEPS")))
        .unwrap();
    steps.splice(at..=at, diag_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("FW_STEPS")))
        .unwrap();
    steps.splice(at..=at, firewall_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("SSH_STEPS")))
        .unwrap();
    steps.splice(at..=at, ssh_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("SFTP_STEPS")))
        .unwrap();
    steps.splice(at..=at, sftp_steps().into_iter().chain(wasm_steps()));
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("IPV6_STEPS")))
        .unwrap();
    steps.splice(at..=at, ipv6);
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("QEMU_NET_STEPS")))
        .unwrap();
    steps.splice(at..=at, qemu_net);
    steps
}

/// earlier, on QEMU (its monitor pulls the cable; a UDP port reaches the guest's mDNS): the
/// host name and `.local`, `/etc/hosts`, `ip`, a route added and removed, the cable pulled and
/// plugged back (DHCP again).
pub(crate) fn qemu_net_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("hostname seos-test\r"),
        Step::Expect("> "),
        Step::Send("hostname; ping -c 1 seos-test.local\r"),
        Step::Expect("seos-test"),
        Step::Expect("reply from"),
        Step::Expect("> "),
        Step::Do(&mdns_from_host),
        Step::Send("echo '10.0.2.2 gateway-host' > /etc/hosts; ping -c 1 gateway-host\r"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("> "),
        Step::Send("rm /etc/hosts; ip addr; ip route; ip neigh\r"),
        Step::Expect("inet 10.0.2.15/24 dynamic"),
        Step::Expect("default via 10.0.2.2 dev eth0"),
        Step::Expect("10.0.2.2 dev eth0 lladdr"),
        Step::Expect("> "),
        Step::Send("ip route add 192.0.2.0/24 via 10.0.2.2; ip route | grep 192.0.2\r"),
        Step::Expect("192.0.2.0/24 via 10.0.2.2 dev eth0"),
        Step::Send("ip route del 192.0.2.0/24 via 10.0.2.2; echo route-gone\r"),
        Step::Expect("route-gone"),
        // the second card, on virtio-mmio, has its own network:
        // its address by DHCP; 10.0.3.2 (the host there) only through it, both ways.
        Step::Send("ip addr\r"),
        Step::Expect("eth1: <UP,LOWER_UP>"),
        Step::Expect("inet 10.0.3.15/24 dynamic"),
        Step::Expect("> "),
        Step::Send(
            "fetch -o /tmp/e1 http://10.0.3.2:18081/bytes/100000; ls -l /tmp/e1; rm /tmp/e1\r",
        ),
        Step::Expect("100000"),
        Step::Expect("> "),
        Step::Do(&ssh_eth1),
        Step::Do(&|| qemu_monitor("set_link n0 off")),
        Step::Expect("net: eth0 link down"),
        Step::Do(&|| qemu_monitor("set_link n0 on")),
        Step::Expect("net: eth0 link up"),
        Step::Expect("via DHCP"),
        Step::Send("hostname seos\r"),
        Step::Expect("> "),
        // ADR-49: USB pipes, with a stand-in class driver and QEMU's USB stick.
        Step::Send("usbtest\r"),
        Step::Expect("usbtest: a HID device's endpoint: Err(NotPermitted)"),
        Step::Expect("usbtest: IN without a command: Err(Stalled)"),
        Step::Expect("usbtest: clear halt: Ok(())"),
        Step::Expect("usbtest: INQUIRY: QEMU QEMU HARDDISK"),
        Step::Expect("status 0"),
        Step::Expect("usbtest: READ(10): 65536 bytes in one transfer, pattern ok"),
        Step::Expect("usbtest: interrupt IN with nothing to send: Err(TimedOut), Err(TimedOut)"),
        Step::Expect("> "),
        // `usbdisk`, the stick's raw blocks: all of it to a file (on the disk: /tmp
        // is 2 MiB of RAM), then a file onto block 2000 and back (the stick's image is made
        // again at the next run).
        Step::Send("usbdisk\r"),
        Step::Expect("QEMU HARDDISK, 1 MiB (2048 blocks of 512 B)"),
        Step::Send("usbdisk read - /root/u1\r"),
        Step::Expect("usbdisk: read 1048576 bytes"),
        Step::Send(
            "echo stick-roundtrip > /root/u2; usbdisk write - /root/u2 2000; usbdisk read - /root/u3 2000 1; grep stick-roundtrip /root/u3; rm /root/u1 /root/u2 /root/u3\r",
        ),
        Step::Expect("usbdisk: wrote 16 bytes"),
        Step::Expect("usbdisk: read 512 bytes"),
        Step::Expect("\nstick-roundtrip\r"),
        Step::Expect("> "),
    ]
}

/// SSH from the host to the guest's eth1 (port 2223, forwarded to its 10.0.3.15:22).
pub(crate) fn ssh_eth1() -> Result {
    let (code, out) = ssh_tool_at(
        "2223",
        "ssh",
        &["root@127.0.0.1", "echo via-eth1"],
        &[],
        None,
    )?;
    if code != 0 || !out.contains("via-eth1") {
        return Err(format!("ssh through eth1: {code} {out:?}"));
    }
    println!("ssh: a session through eth1 (port 2223)");
    Ok(())
}

/// a DNS query from the host to the guest's mDNS responder (UDP 5353 forwarded from
/// 127.0.0.1:15353): `seos-test.local` must answer 10.0.2.15.
pub(crate) fn mdns_from_host() -> Result {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    // A query: id 0x5e05, no flags, one question: seos-test.local A IN.
    let mut q = vec![0x5e, 0x05, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in ["seos-test", "local"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    let mut answer = [0u8; 512];
    for _ in 0..3 {
        s.send_to(&q, "127.0.0.1:15353")
            .map_err(|e| e.to_string())?;
        if let Ok(n) = s.recv(&mut answer) {
            // The answer's id, then 10.0.2.15 somewhere in its records.
            if answer[..2] == [0x5e, 0x05] && answer[..n].windows(4).any(|w| w == [10, 0, 2, 15]) {
                println!("mDNS: seos-test.local answered 10.0.2.15");
                return Ok(());
            }
        }
    }
    Err("mDNS: no answer for seos-test.local".into())
}

/// earlier, on QEMU (its user networking has IPv6 and reaches the host's IPv6 Internet;
/// VirtualBox's NAT has none): addresses, ping over IPv6, fragments, a fetch through fec0::2,
/// example.com over IPv6, and UDP's "port unreachable".
pub(crate) fn ipv6_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("ifconfig\r"),
        Step::Expect("inet6 fe80::"),
        Step::Expect("inet6 fec0::"),
        Step::Expect("> "),
        Step::Send("ping -6 -c 2 fec0::2\r"),
        Step::Expect("reply from fec0::2: seq=1"),
        Step::Expect("> "),
        Step::Send("ping -c 1 -s 1400 127.0.0.1\r"),
        Step::Expect("reply from 127.0.0.1: seq=1"),
        Step::Expect("> "),
        Step::Send("ping -c 1 -t 64 ::1\r"),
        Step::Expect("reply from ::1: seq=1"),
        Step::Expect("> "),
        Step::Send("fetch -o /tmp/v6 http://[fec0::2]:18081/bytes/100\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (100 bytes)"),
        // Either family: happy eyeballs takes whichever answers first, which depends on the
        // host's network that day (IPv6 itself is checked above, through fec0::2).
        Step::Online(
            "fetch -v -o /tmp/ex https://example.com\r",
            "fetch: connected to example.com:443 (",
        ),
        Step::Expect("fetch: HTTP/1.1 200 OK"),
        Step::Send("echo x | nc -u -w 2 127.0.0.1 9\r"),
        Step::Expect("nc: read: connection refused"),
    ]
}

/// earlier, as root: the clock set by SNTP, then `fetch https://` against the test host's
/// servers (`tls_server`) and the real Internet. The clock, set wrong on purpose, is set again
/// by restarting `net`.
pub(crate) fn https_steps() -> Vec<Step<'static>> {
    let mut steps = vec![
        // SNTP may still be on its way (VirtualBox): ask again after 1, 2 and 4 s.
        Step::Send("date; sleep 1; date; sleep 2; date; sleep 4; date\r"),
        Step::Expect(" UTC (ntp)"),
        Step::Expect("> "),
        // Then once more: the host's clock is noted at this one (check_clock reads the last).
        Step::Send("date\r"),
        Step::Expect(" UTC (ntp)"),
        Step::Do(&note_clock),
        Step::Send("fetch -o /tmp/ca.pem http://10.0.2.2:18081/ca.pem\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/100000 > /tmp/b\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (100000 bytes)"),
    ];
    // The test CA unknown, a certificate for another name, a self-signed one, another CA's.
    for (cacert, port, want) in [
        ("", 18443, "not from a trusted authority"),
        ("--cacert /tmp/ca.pem ", 18444, "is for another name"),
        (
            "--cacert /tmp/ca.pem ",
            18445,
            "not from a trusted authority",
        ),
        (
            "--cacert /tmp/ca.pem ",
            18446,
            "not from a trusted authority",
        ),
    ] {
        let cmd = format!("fetch {cacert}https://10.0.2.2:{port}/bytes/10\r");
        steps.push(Step::Send(cmd.leak()));
        steps.push(Step::Expect(want));
    }
    steps.extend([
        Step::Online(
            "fetch https://example.com | grep title\r",
            "<title>Example Domain</title>",
        ),
        Step::Online(
            "fetch https://expired.badssl.com/\r",
            "the server's certificate has expired",
        ),
        // The clock by hand: in 2100 the certificate has expired; in 2001 the clock is wrong.
        Step::Send("date -s 4102444800; date\r"),
        Step::Expect("2100-01-01 00:00:0"),
        Step::Expect("(set by hand)"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/10\r"),
        Step::Expect("the server's certificate has expired"),
        Step::Send("date -s 1000000000\r"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/10\r"),
        Step::Expect("the system clock is wrong"),
        // A restarted net sets the clock again (SNTP).
        Step::Send("svc restart net\r"),
        Step::Expect("net: time from"),
    ]);
    steps
}

/// The host's time when the guest printed its `date` (seconds since the epoch).
pub(crate) static HOST_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn note_clock() -> Result {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    HOST_CLOCK.store(now.as_secs(), Ordering::Relaxed);
    Ok(())
}

/// the guest's `date` (set by SNTP) within a second of the host's.
/// `df`'s size of `/` (KiB) matches the size `fs` printed when it mounted it (MiB). /// `df` printed the number of 4 KiB blocks as KiB.
pub(crate) fn check_df(out: &str) -> Result {
    let mounted: u64 = out
        .split("fs: / is ext3 (")
        .nth(1)
        .and_then(|r| r.split(" MiB").next())
        .and_then(|n| n.trim().parse().ok())
        .ok_or("no \"fs: / is ext3\" line")?;
    let df: u64 = out
        .split("MOUNTED ON")
        .nth(1)
        .and_then(|r| r.lines().nth(1))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .ok_or("no df output")?;
    println!("df: / is {df} KiB; fs mounted {mounted} MiB");
    if df / 1024 == mounted || df / 1024 + 1 == mounted {
        Ok(())
    } else {
        Err(format!("df says / is {df} KiB, fs mounted {mounted} MiB"))
    }
}

pub(crate) fn check_clock(out: &str) -> Result {
    let line = out
        .lines()
        .rev()
        .find(|l| l.contains(" UTC (ntp)"))
        .ok_or("no `date` output")?;
    let at = line.find(" UTC (ntp)").unwrap();
    let text = line.get(at.saturating_sub(19)..at).unwrap_or("");
    let n: Vec<u64> = text
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|v| v.parse().ok())
        .collect();
    let [y, mo, d, h, mi, s] = n[..] else {
        return Err(format!("cannot read the date in {line:?}"));
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let (y, mo) = if mo <= 2 { (y - 1, mo + 12) } else { (y, mo) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * (mo - 3) + 2) / 5 + d - 719_469;
    let guest = days * 86_400 + h * 3600 + mi * 60 + s;
    let host = HOST_CLOCK.load(Ordering::Relaxed);
    let skew = guest as i64 - host as i64;
    println!("METRIC clock_skew_seconds {}", skew.unsigned_abs());
    if skew.abs() > 1 {
        return Err(format!("the guest's clock is {skew} s off the host's"));
    }
    Ok(())
}

/// Boots to the prompt, presses the power button, and waits for the machine to power off.
pub(crate) fn power_button_steps(press: &dyn Fn() -> Result) -> Vec<Step<'_>> {
    vec![
        Step::Expect("INIT READY"),
        Step::Expect("login: "),
        Step::Do(press),
        Step::Off,
    ]
}

pub(crate) fn with_tail(e: String, out: &str) -> String {
    let tail: Vec<&str> = out.lines().rev().take(30).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    format!("{e}\n--- last output ---\n{}", tail.join("\n"))
}

pub(crate) fn metrics(out: &str) -> Vec<(String, u64)> {
    out.lines()
        // `ui` prints its own lines straight to the UART, maybe after a prompt.
        .filter_map(|l| l.split_once("METRIC ")?.1.split_once('='))
        .filter_map(|(k, v)| Some((k.to_owned(), v.trim().parse().ok()?)))
        .collect()
}

pub(crate) fn test(verbose: bool) -> Result {
    SESSION_SECS.store(DEMO_TIMEOUT.as_secs(), Ordering::Relaxed);
    let loader = build(Platform::Qemu, false, true)?;
    tls_server()?;
    disk_image(&qemu_disk(), None)?;
    let start = Instant::now();
    let (typed, junk) = (typed_input(), junk_input());
    let out = boot(
        "demo",
        &loader,
        &demo_steps(
            &typed,
            &junk,
            // Headless: no desktop; every other step the same.
            if headless() {
                headless_usb_steps(Target::Qemu)
            } else {
                qemu_usb_steps()
            },
            ipv6_steps(),
            qemu_net_steps(),
        ),
    )?;
    if verbose {
        print!("{out}");
    }
    if !headless() {
        check_desktop_ram(&out)?;
        check_window_moves(&out)?;
    }
    check_clock(&out)?;
    check_df(&out)?;
    check_usb_ready(&out)?;
    check_keygen(&out)?;
    println!("boot test: PASS ({:.1}s)", start.elapsed().as_secs_f64());
    // The file written in the demo is on the disk, and the host's fsck finds no error.
    let note = host_check(&qemu_disk(), "/docs/note.txt")?;
    // the `grab` step's memory all came back.
    let (before, after) = (
        host_check(&qemu_disk(), "/root/free-before")?,
        host_check(&qemu_disk(), "/root/free-after")?,
    );
    // `free`'s last column (KiB). Services may have grown their caches meanwhile (fs read and
    // wrote files): a leak of `grab`'s would be its whole take, many MiB.
    let free_kib = |line: &str| -> Option<u64> { line.split_whitespace().nth(4)?.parse().ok() };
    let (Some(b), Some(a)) = (free_kib(&before), free_kib(&after)) else {
        return Err(format!("free before grab {before:?}, after {after:?}"));
    };
    if b.abs_diff(a) > 2048 {
        return Err(format!("grab: {b} KiB free before, {a} KiB after"));
    }
    println!("grab: {b} KiB free before, {a} KiB after");
    if note != "xin chao\n" {
        return Err(format!("/docs/note.txt on the disk holds {note:?}"));
    }
    println!("disk check on the host: PASS (e2fsck clean, /docs/note.txt read back)");

    let press = || qemu_monitor("system_powerdown");
    let steps = power_button_steps(&press);
    boot("power-button", &loader, &steps)?;
    println!("power button test: PASS");

    // a file saved 2 s before the power is cut (the session ends by killing QEMU)
    // is on the disk: fs writes back within a second.
    boot(
        "power-cut",
        &loader,
        &[
            Step::Expect("login: "),
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root-pw\r"),
            Step::Expect("/root> "),
            Step::Send("echo kept > /root/kept.txt; sleep 2; echo saved-before-cut\r"),
            Step::Expect("saved-before-cut"),
            Step::Expect("> "),
        ],
    )?;
    let kept = host_check(&qemu_disk(), "/root/kept.txt")?;
    if kept != "kept\n" {
        return Err(format!(
            "after the power cut, /root/kept.txt holds {kept:?}"
        ));
    }
    println!("power cut test: PASS (a file saved 2 s before is on the disk)");
    power_cut_during_writes(
        &|name, steps| boot(name, &loader, steps).map(drop),
        &|path| host_check(&qemu_disk(), path),
    )?;

    watchdog_tests(&|name, steps| boot(name, &loader, steps).map(drop), true)?;

    // A panic must report its location and message, then stop.
    let dir = root().join("target/panic-test");
    sh(cargo_sel4("build")
        .args(["--features", "panic-test", "--target-dir"])
        .arg(&dir))?;
    let loader = boot_image(Platform::Qemu, &dir.join(TARGET).join("debug/init.elf"))?;
    boot(
        "panic",
        &loader,
        &[
            Step::Expect("panicked at servers/init/src/main.rs"),
            Step::Expect("panic-test requested"),
        ],
    )?;
    println!("panic test: PASS");

    // The UEFI boot is VirtualBox's path, from an NVMe disk; edk2 boots no SD card here.
    if sd() {
        println!("UEFI boot test: skipped (--sd)");
        return Ok(());
    }
    uefi_test()
}

/// The VirtualBox boot path on QEMU: edk2 starts the EFI elfloader from the GPT disk, and the
/// system comes up with the BARs the firmware assigned. `test`'s last session; alone as
/// `cargo xtask uefi [--assured]`.
pub(crate) fn uefi_test() -> Result {
    let disk = image(Platform::QemuEfi, false, false)?;
    boot_with(
        "uefi",
        qemu_efi(&disk),
        &[
            Step::Expect("UEFI firmware"),
            Step::Expect("ELF-loader started"),
            Step::Expect("seOS login: "),
            // root's first login (a new disk), for `update_tests`' sessions.
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root\r"),
            Step::Expect("New password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Retype new password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Password changed."),
            Step::Expect("/root> "),
            Step::Send("sync\r"),
            Step::Expect("/root> "),
        ],
    )?;
    println!("UEFI boot test: PASS");
    update_tests(
        &|name, steps| boot_with(&format!("uefi-{name}"), qemu_efi(&disk), steps).map(drop),
        &|path| host_check(&disk, path),
    )
}

/// The version `real.upd`, a test disk's own system as a bundle, says it holds: above any
/// release, as `update apply` refuses older ones.
pub(crate) const UPDATE_TEST_VERSION: &str = "999.0.0+update-test";

/// ADR-64: remote updates on a disk booted through the chooser, one session per
/// boot sequence (`session` cuts the power when its steps end):
/// 1. `update apply` writes slot B and restarts; the chooser tries B, `fs` mounts its system,
///    `svcmgr` confirms it a minute later;
/// 2. the same from B back to A;
/// 3. a bundle whose boot image the firmware refuses: the chooser goes back to A, `update
///    status` says the trial failed;
/// 4. the power cut while `update apply` writes slot B: the next boot starts A, and B is
///    shown as not whole; the host's `e2fsck` passes (`check`).
pub(crate) fn update_tests(
    session: &dyn Fn(&str, &[Step]) -> Result,
    check: &dyn Fn(&str) -> Result<String>,
) -> Result {
    SESSION_SECS.fetch_max(400, Ordering::Relaxed);
    let login = [
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
    ];
    let apply = "update apply /usr/local/share/update-tests/real.upd\r";
    // Each session ends with a power cut; the host checks the disk after each.
    let checked = |name: &str, steps: &[Step]| -> Result {
        session(name, steps)?;
        check("/etc/fs").map_err(|e| format!("after {name}: {e}"))?;
        Ok(())
    };
    for (name, from, to) in [("update-a-to-b", "A", "B"), ("update-b-to-a", "B", "A")] {
        let leak = |t: String| -> &'static str { Box::leak(t.into_boxed_str()) };
        let mut steps = vec![Step::Expect(leak(format!(
            "seOS chooser: starting slot {from}\r"
        )))];
        steps.extend(login.iter().copied());
        steps.extend([
            Step::Send("update status\r"),
            Step::Expect(leak(format!("slot {from}: seOS "))),
            Step::Expect("/root> "),
            Step::Send(apply),
            Step::Expect(leak(format!(
                "seOS {UPDATE_TEST_VERSION} is signed and whole; writing it to slot {to}"
            ))),
            Step::Expect(leak(format!(
                "slot {to} holds seOS {UPDATE_TEST_VERSION} (written and read back in"
            ))),
            Step::Expect(leak(format!("seOS chooser: starting slot {to} (on trial)"))),
            Step::Expect(leak(format!("fs: /bin, /sbin, /usr from system slot {to}"))),
        ]);
        steps.extend(login.iter().copied());
        steps.extend([
            Step::Expect(leak(format!(
                "svcmgr: slot {to} confirmed: seOS {UPDATE_TEST_VERSION}"
            ))),
            Step::Send("update status\r"),
            Step::Expect(leak(format!(
                "slot {to}: seOS {UPDATE_TEST_VERSION} (running, starts by default)"
            ))),
            Step::Expect("/root> "),
        ]);
        let started = Instant::now();
        checked(name, &steps)?;
        println!(
            "update test, slot {from} to {to}: PASS ({:.0} s: written, read back, tried, confirmed)",
            started.elapsed().as_secs_f64()
        );
    }
    let mut steps = vec![Step::Expect("seOS chooser: starting slot A\r")];
    steps.extend(login.iter().copied());
    steps.extend([
        Step::Send("update apply /usr/local/share/update-tests/good.upd\r"),
        Step::Expect("seOS chooser: starting slot B (on trial)"),
        Step::Expect("seOS chooser: slot B did not start"),
        Step::Expect("seOS chooser: starting slot A\r"),
        Step::Expect("fs: /bin, /sbin, /usr from system slot A"),
    ]);
    steps.extend(login.iter().copied());
    steps.extend([
        Step::Send("update status\r"),
        Step::Expect("slot B: seOS 999.0.1-test (its trial failed)"),
        Step::Expect("/root> "),
    ]);
    checked("update-refused", &steps)?;
    println!("update test, a boot image the firmware refuses: PASS (back on slot A)");
    // The power goes as soon as `update` says it writes: the slot is marked not whole by
    // then, and the writing takes a second or two on QEMU (a later cut finds it done).
    let mut steps = vec![Step::Expect("seOS chooser: starting slot A\r")];
    steps.extend(login.iter().copied());
    steps.extend([Step::Send(apply), Step::Expect("writing it to slot B")]);
    checked("update-power-cut", &steps)?;
    let mut steps = vec![Step::Expect("seOS chooser: starting slot A\r")];
    steps.extend(login.iter().copied());
    steps.extend([
        Step::Send("update status\r"),
        Step::Expect("slot B: empty or partly written"),
        Step::Expect("/root> "),
    ]);
    checked("update-after-cut", &steps)?;
    println!(
        "update test, a power cut while writing slot B: PASS (slot A starts, B not whole, e2fsck clean)"
    );
    Ok(())
}

/// Definition of Done code checks.
/// the edge plan's target demo, automatic. The headless build boots;
/// from the Mac, SSH and `scp` put WebAssembly modules written in Rust, C and Go on it; they
/// run side by side with a web server the Mac's HTTP client reaches; `crash.wasm` fails twice
/// (a trap, an endless loop) and only it ends. IPv4 from the Mac: QEMU cannot forward a host
/// IPv6 port; `sshd` listens on IPv6 too.
pub(crate) fn demo_edge() -> Result {
    let dir = root().join("target/demo-edge");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // The modules, built on the Mac: Rust (examples/wasm), C (clang, wasi-libc), Go (TinyGo).
    let examples = root().join("examples/wasm");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(examples.join("Cargo.toml")))?;
    for m in ["web", "wc"] {
        fs::copy(
            examples.join(format!("target/wasm32-wasip1/release/{m}.wasm")),
            dir.join(format!("{m}.wasm")),
        )
        .map_err(|e| format!("{m}.wasm: {e}"))?;
    }
    let prefix = |formula: &str| -> Result<String> {
        let out = Command::new("brew")
            .args(["--prefix", formula])
            .output()
            .map_err(|e| format!("brew: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let hint =
        "C and Go modules need: brew bundle (llvm, lld, wasi-libc, wasi-runtimes, go, tinygo)";
    sh(Command::new(format!("{}/bin/clang", prefix("llvm")?))
        .args(["--target=wasm32-wasip1", "-O2"])
        .arg(format!(
            "--sysroot={}/share/wasi-sysroot",
            prefix("wasi-libc")?
        ))
        .arg("-o")
        .arg(dir.join("hello-c.wasm"))
        .arg(examples.join("c/hello.c")))
    .map_err(|e| format!("{e} ({hint})"))?;
    sh(Command::new("tinygo")
        .args(["build", "-target=wasip1", "-o"])
        .arg(dir.join("hello-go.wasm"))
        .arg(examples.join("go/hello.go")))
    .map_err(|e| format!("{e} ({hint})"))?;
    // ADR-42: each also compiled and signed for /bin/aot; the demo runs twice.
    let key = aotc::dev_key()?;
    for m in ["web", "wc", "hello-c", "hello-go"] {
        let wasm = fs::read(dir.join(format!("{m}.wasm"))).map_err(|e| e.to_string())?;
        fs::write(dir.join(format!("{m}.aot")), aotc::make(&wasm, &key)?)
            .map_err(|e| e.to_string())?;
    }
    HEADLESS.store(true, Ordering::Relaxed);
    // the demo runs on both engines (about 3 minutes).
    SESSION_SECS.store(400, Ordering::Relaxed);
    let out = build(Platform::Qemu, true, true).and_then(|loader| {
        disk_image(&qemu_disk(), None)?;
        boot(
            "demo-edge",
            &loader,
            &[
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect(": "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                ssh_authorize_step(),
                Step::Expect("keys-set"),
                Step::Expect("> "),
                Step::Do(&edge_upload),
                // The web server, from the console: it outlives the SSH sessions below.
                Step::Send("run --net 'listen tcp 80' /root/web.wasm &\r"),
                Step::Expect("web: serving on port 80"),
                Step::Do(&edge_run),
                // again, every module compiled ahead of time (/bin/aot).
                Step::Send("kill run\r"),
                Step::Expect("> "),
                Step::Send("run --engine aot --net 'listen tcp 80' /root/web.wasm &\r"),
                Step::Expect("web: serving on port 80"),
                Step::Do(&edge_run_aot),
                // ADR-43: a WASI 0.2 HTTP component on port 80, reached from the Mac
                // (the host's 8080) as a browser would.
                Step::Send("kill aot\r"),
                Step::Expect("> "),
                Step::Send(
                    "run --net 'listen tcp 80' /usr/share/wasm/examples/hello_http.wasm &\r",
                ),
                Step::Expect("serving wasi:http on port 80"),
                Step::Do(&edge_http),
                Step::Send("shutdown\r"),
                Step::Expect("Powering off."),
                Step::Off,
            ],
        )
    });
    HEADLESS.store(false, Ordering::Relaxed);
    let out = out?;
    let m = metrics(&out);
    let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|&(_, v)| v);
    if let Some(prompt) = get("prompt_us") {
        let ms = prompt.saturating_sub(get("selftest_us").unwrap_or(0)) as f64 / 1000.0;
        println!("demo-edge: boot to the login prompt in {ms:.1} ms of the VM's time");
    }
    println!("DEMO-EDGE: PASS");
    Ok(())
}

/// `demo-edge`: the modules go up over SSH.
pub(crate) fn edge_upload() -> Result {
    let dir = root().join("target/demo-edge");
    let files: Vec<String> = ["web", "wc", "hello-c", "hello-go"]
        .iter()
        .flat_map(|m| ["wasm", "aot"].map(|x| dir.join(format!("{m}.{x}")).display().to_string()))
        .collect();
    let mut args: Vec<&str> = vec!["-q"];
    args.extend(files.iter().map(String::as_str));
    args.push("root@127.0.0.1:/root/");
    let (code, out) = ssh_tool("scp", &args, &[], None)?;
    if code != 0 {
        return Err(format!("scp of the modules: {code} {out:?}"));
    }
    println!(
        "demo-edge: scp put 4 modules on seOS, each also compiled and signed (Rust: web, wc; C: hello-c; Go: hello-go)"
    );
    Ok(())
}

/// `edge_run` with every module on `/bin/aot`.
pub(crate) fn edge_run_aot() -> Result {
    AOT.store(true, Ordering::Relaxed);
    let r = edge_run();
    AOT.store(false, Ordering::Relaxed);
    r
}

/// the HTTP component answers the Mac, as a browser would ask it.
pub(crate) fn edge_http() -> Result {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect("127.0.0.1:8080")
        .map_err(|e| format!("port 8080 (hello_http): {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| e.to_string())?;
    write!(s, "GET / HTTP/1.1\r\nHost: localhost:8080\r\n\r\n").map_err(|e| e.to_string())?;
    let mut answer = String::new();
    s.read_to_string(&mut answer)
        .map_err(|e| format!("hello_http: {e}"))?;
    if !answer.starts_with("HTTP/1.1 200")
        || !answer.contains("Hello from a WASI 0.2 component on seOS")
    {
        return Err(format!("hello_http answered {answer:?}"));
    }
    println!("demo-edge: a WASI 0.2 HTTP component answered the Mac on port 8080");
    Ok(())
}

/// `demo-edge`: the modules run beside the web server; `crash.wasm` fails and ends alone.
pub(crate) fn edge_run() -> Result {
    let page = |what: &str| -> Result {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect("127.0.0.1:8080")
            .map_err(|e| format!("port 8080 ({what}): {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(20)))
            .map_err(|e| e.to_string())?;
        write!(s, "GET / HTTP/1.0\r\n\r\n").map_err(|e| e.to_string())?;
        let mut body = String::new();
        s.read_to_string(&mut body)
            .map_err(|e| format!("web.wasm ({what}): {e}"))?;
        if !body.contains("Hello from WebAssembly on seOS") {
            return Err(format!("web.wasm ({what}) answered {body:?}"));
        }
        Ok(())
    };
    page("before")?;
    let crash = "/usr/share/wasm/crash.wasm";
    let run = run_cmd();
    let line = format!(
        "{run} /root/hello-c.wasm edge; {run} /root/hello-go.wasm edge; echo one two three | {run} /root/wc.wasm; \
         {run} {crash} oob; echo oob=$?; {run} --fuel 200 {crash} loop; echo loop=$?; ping -c 3 10.0.2.2"
    );
    let (code, out) = ssh_run(&["root@127.0.0.1", &line], &[], None)?;
    for want in [
        "hello from C on seOS",
        "hello from Go on seOS",
        "      1       3      14",
        "oob=134",
        "loop=152",
    ] {
        if !out.contains(want) {
            return Err(format!("demo-edge: no {want:?} in {out:?} (exit {code})"));
        }
    }
    let worst = out
        .lines()
        .filter_map(|l| {
            l.split("time=")
                .nth(1)?
                .strip_suffix(" ms")?
                .parse::<f64>()
                .ok()
        })
        .fold(0.0, f64::max);
    page("after the crashes")?;
    println!(
        "demo-edge ({}): hello-c, hello-go and wc ran beside web.wasm, which served the Mac",
        engine_label()
    );
    println!(
        "demo-edge: crash.wasm trapped (134) and looped (stopped, 152); web.wasm still serves; ping to the gateway at most {worst:.3} ms"
    );
    Ok(())
}
