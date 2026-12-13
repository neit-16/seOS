//! What the Mac runs or reaches during the tests: its servers, SSH, SCP and SFTP.

use super::*;

/// Boots the image on QEMU, runs `steps` against the serial console and returns everything
/// printed; the output is kept in `log_dir()/<log>.log`.
/// The test host's HTTP server for `netbench`: `GET /bytes/<n>` answers `n` bytes.
/// The guest reaches it at 10.0.2.2:18081 through QEMU's user networking or VirtualBox's NAT.
pub(crate) fn host_server() -> Result {
    use std::io::{Read, Write};
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if STARTED.get().is_some() {
        return Ok(());
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:18081")
        .map_err(|e| format!("test HTTP server on port 18081: {e}"))?;
    // QEMU's user networking takes the guest's fec0::2 to the host's ::1.
    let listener6 = std::net::TcpListener::bind("[::1]:18081").ok();
    let serve = move |listener: std::net::TcpListener| {
        // A thread per connection, and a read limit: one client that never sends its request
        // must not stall the others.
        for mut conn in listener.incoming().flatten() {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head);
                // Every connection and its request line, with the time: evidence for a fetch
                // that times out (VirtualBox, 2 runs in 46).
                if let Ok(mut f) = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_dir().join("host-server.log"))
                {
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let peer = conn.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                    let line = head.lines().next().unwrap_or("(no request)");
                    let _ = writeln!(f, "{stamp} {peer} {line}");
                }
                // the test CA, for `fetch --cacert`.
                if head.starts_with("GET /ca.pem ") {
                    let pem = fs::read(tls_dir().join("ca.pem")).unwrap_or_default();
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        pem.len()
                    );
                    let _ = conn.write_all(&pem);
                    return;
                }
                let path = head.split_whitespace().nth(1).unwrap_or("");
                let method = head.split_whitespace().next().unwrap_or("");
                // the method, the X-Test header and the body, echoed back.
                if path == "/echo" {
                    let len: usize = http_header(&head, "content-length")
                        .and_then(|l| l.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; len.min(1 << 20)];
                    let _ = conn.read_exact(&mut body);
                    let text = format!(
                        "{method} {path} x-test={} {}",
                        http_header(&head, "x-test").unwrap_or("-"),
                        String::from_utf8_lossy(&body)
                    );
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    return;
                }
                // /redirect/N sends to /redirect/N-1, then /redirect/0 to /bytes/10: N+1 redirects.
                if let Some(n) = path
                    .strip_prefix("/redirect/")
                    .and_then(|n| n.parse::<u32>().ok())
                {
                    let to = if n == 0 {
                        "/bytes/10".to_string()
                    } else {
                        format!("/redirect/{}", n - 1)
                    };
                    let _ = write!(
                        conn,
                        "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    return;
                }
                let n: usize = path
                    .strip_prefix("/bytes/")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                // `Range: bytes=K-` (fetch -C -).
                let from: Option<usize> = http_header(&head, "range")
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.strip_suffix('-'))
                    .and_then(|k| k.parse().ok());
                let left = match from {
                    Some(k) if k >= n => {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        return;
                    }
                    Some(k) => {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {k}-{}/{n}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            n - 1,
                            n - k
                        );
                        n - k
                    }
                    None => {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n"
                        );
                        n
                    }
                };
                let block = vec![b'x'; 64 << 10];
                let mut left = if method == "HEAD" { 0 } else { left };
                while left > 0 {
                    let k = left.min(block.len());
                    if conn.write_all(&block[..k]).is_err() {
                        break;
                    }
                    left -= k;
                }
            });
        }
    };
    if let Some(l6) = listener6 {
        std::thread::spawn(move || serve(l6));
    }
    std::thread::spawn(move || serve(listener));
    // `nc` from the guest: read until the end of data, answer, close.
    let nc = std::net::TcpListener::bind("127.0.0.1:18090")
        .map_err(|e| format!("test nc server on port 18090: {e}"))?;
    std::thread::spawn(move || {
        for mut conn in nc.incoming().flatten() {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
            let mut got = String::new();
            let _ = conn.read_to_string(&mut got);
            let _ = write!(conn, "hello-from-host: {}", got.trim());
        }
    });
    diag_servers()?;
    let _ = STARTED.set(());
    Ok(())
}

/// A header's value in an HTTP request head.
pub(crate) fn http_header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// how many requests the test proxy has served.
pub(crate) static PROXY_USED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
/// the guest's capture file, sent with `nc`.
pub(crate) fn pcap_file() -> PathBuf {
    log_dir().join("capture.pcap")
}

/// the earlier host side: an HTTP proxy (18082: `CONNECT` and absolute URLs; the guest's
/// 10.0.2.2 is this host's 127.0.0.1), the netperf reference server (TCP and UDP 15001), and a
/// sink that keeps what `nc` sends to 18091 (the capture file).
pub(crate) fn diag_servers() -> Result {
    use std::io::{Read, Write};
    let bind = |port: u16| {
        std::net::TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("test server on port {port}: {e}"))
    };
    let proxy = bind(18082)?;
    std::thread::spawn(move || {
        for mut conn in proxy.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let mut words = head.split_whitespace();
                let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let (authority, rest) = if method == "CONNECT" {
                    (target, String::new())
                } else {
                    let Some(url) = target.strip_prefix("http://") else {
                        let _ = conn.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                        return;
                    };
                    let (a, path) = url.split_at(url.find('/').unwrap_or(url.len()));
                    // The request as a server wants it: the path only.
                    (
                        a,
                        head.replacen(target, if path.is_empty() { "/" } else { path }, 1),
                    )
                };
                let authority = authority.replace("10.0.2.2", "127.0.0.1");
                let Ok(mut up) = std::net::TcpStream::connect(&authority) else {
                    let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
                    return;
                };
                PROXY_USED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if method == "CONNECT" {
                    let _ = conn.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
                } else {
                    let _ = up.write_all(rest.as_bytes());
                }
                let _ = conn.set_read_timeout(None);
                let (mut a, mut b) = (conn.try_clone().unwrap(), up.try_clone().unwrap());
                let t = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut a, &mut b);
                    let _ = b.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut up, &mut conn);
                let _ = conn.shutdown(std::net::Shutdown::Both);
                let _ = t.join();
            });
        }
    });
    // netperf over TCP: the header line, data until the end, then the result.
    let tcp = bind(15001)?;
    std::thread::spawn(move || {
        for mut conn in tcp.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
                let mut buf = vec![0u8; 64 << 10];
                let (mut got, mut start, mut header) = (0usize, Instant::now(), true);
                while let Ok(n) = conn.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if header {
                        header = false;
                        start = Instant::now();
                        got += n - buf[..n]
                            .iter()
                            .position(|&b| b == b'\n')
                            .map_or(n, |i| i + 1);
                    } else {
                        got += n;
                    }
                }
                let us = start.elapsed().as_micros();
                let _ = writeln!(conn, "RESULT {got} {us}");
            });
        }
    });
    // netperf over UDP: count, track the highest sequence number and the jitter (RFC 3550);
    // the end marker gets got, lost, jitter (µs) back.
    let udp = std::net::UdpSocket::bind("127.0.0.1:15001")
        .map_err(|e| format!("test server on UDP port 15001: {e}"))?;
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let (mut got, mut top, mut jitter, mut last) = (0u64, 0u64, 0i64, None::<i64>);
        let epoch = Instant::now();
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            if n < 12 {
                continue;
            }
            let seq = u32::from_le_bytes(buf[..4].try_into().unwrap());
            if seq == u32::MAX {
                let mut r = Vec::new();
                for v in [got, top.saturating_sub(got), jitter as u64] {
                    r.extend_from_slice(&v.to_le_bytes());
                }
                let _ = udp.send_to(&r, from);
                (got, top, jitter, last) = (0, 0, 0, None);
                continue;
            }
            // The clocks differ; only the change in transit time counts.
            let sent = u64::from_le_bytes(buf[4..12].try_into().unwrap()) as i64;
            let transit = epoch.elapsed().as_micros() as i64 - sent;
            if let Some(prev) = last {
                jitter += ((transit - prev).abs() - jitter) / 16;
            }
            last = Some(transit);
            got += 1;
            top = top.max(seq as u64 + 1);
        }
    });
    // What `nc` sends: 18091 the capture file, 18092 httpd's certificate (18).
    for (port, file, what) in [
        (18091, pcap_file(), "pcap"),
        (18092, log_dir().join("httpd.pem"), "cert"),
    ] {
        let sink = bind(port)?;
        std::thread::spawn(move || {
            for mut conn in sink.incoming().flatten() {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let mut got = Vec::new();
                let _ = conn.read_to_end(&mut got);
                // The run's log directory is made when its first log is written: maybe not yet.
                let saved = fs::create_dir_all(log_dir()).and_then(|()| fs::write(&file, &got));
                let _ = match saved {
                    Ok(()) => write!(conn, "{what}-saved {} bytes", got.len()),
                    Err(e) => write!(conn, "{what}-not-saved: {e}"),
                };
            }
        });
    }
    Ok(())
}

/// a connection from the host to the guest's `port` (through the NAT's forward
/// from 18400 + port): a line, then the end of data.
pub(crate) fn tcp_probe(port: u16, line: &str) -> Result {
    use std::io::{Read, Write};
    std::thread::sleep(Duration::from_secs(1));
    let mut s = std::net::TcpStream::connect(("127.0.0.1", 18400 + port))
        .map_err(|e| format!("port {}: {e}", 18400 + port))?;
    let _ = s.write_all(format!("{line}\n").as_bytes());
    let _ = s.shutdown(std::net::Shutdown::Write);
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.read_to_end(&mut Vec::new());
    Ok(())
}

/// the host's curl fetches the guest's `httpd --tls` (8443, forwarded), trusting
/// the certificate the guest sent; the page must be seOS's.
pub(crate) fn https_from_host() -> Result {
    let pem = log_dir().join("httpd.pem");
    let out = Command::new("curl")
        .args(["-sS", "--max-time", "20", "--cacert"])
        .arg(&pem)
        .arg("https://localhost:8443/")
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    let page = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && page.contains("Hello from seOS") {
        println!("host curl: https://localhost:8443/ verified with the guest's certificate");
        Ok(())
    } else {
        Err(format!(
            "curl --cacert {} https://localhost:8443/: {page}{}",
            pem.display(),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// the host's OpenSSH client key (made once per run with the host's `ssh-keygen`).
pub(crate) fn ssh_key() -> Result<PathBuf> {
    static KEY: OnceLock<PathBuf> = OnceLock::new();
    if let Some(k) = KEY.get() {
        return Ok(k.clone());
    }
    let dir = log_dir().join("ssh");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let key = dir.join("id_ed25519");
    let _ = fs::remove_file(&key);
    let _ = fs::remove_file(key.with_extension("pub"));
    sh(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "seos-test", "-f"])
        .arg(&key))?;
    let _ = KEY.set(key.clone());
    Ok(key)
}

/// The step that installs the host's public key as root's `authorized_keys` in the guest.
pub(crate) fn ssh_authorize_step() -> Step<'static> {
    let line = ssh_key()
        .and_then(|k| fs::read_to_string(k.with_extension("pub")).map_err(|e| e.to_string()))
        .unwrap_or_default();
    let cmd = format!(
        "mkdir /root/.ssh; echo '{}' > /root/.ssh/authorized_keys; echo keys-set\r",
        line.trim()
    );
    Step::Send(cmd.leak())
}

/// OpenSSH on the host to the guest's sshd (port 2222, forwarded to 22): `args` after the
/// common options; `stdin` fed slowly (a line, then a pause), `askpass` a password.
pub(crate) fn ssh_run(
    args: &[&str],
    stdin: &[&str],
    askpass: Option<&str>,
) -> Result<(i32, String)> {
    ssh_tool("ssh", args, stdin, askpass)
}

/// `ssh`, `scp` or `sftp` with the common options (scp and sftp take `-P`).
pub(crate) fn ssh_tool(
    tool: &str,
    args: &[&str],
    stdin: &[&str],
    askpass: Option<&str>,
) -> Result<(i32, String)> {
    ssh_tool_at("2222", tool, args, stdin, askpass)
}

/// `ssh_tool` to the host's `port` (2222: the guest's eth0, 2223: its eth1).
pub(crate) fn ssh_tool_at(
    port: &str,
    tool: &str,
    args: &[&str],
    stdin: &[&str],
    askpass: Option<&str>,
) -> Result<(i32, String)> {
    use std::io::Write;
    let mut cmd = Command::new(tool);
    cmd.args([
        if tool == "ssh" { "-p" } else { "-P" },
        port,
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "LogLevel=ERROR",
        "-o",
        "ConnectTimeout=15",
        // Only the test's key: never the user's agent or personal keys.
        "-o",
        "IdentitiesOnly=yes",
        "-o",
        "IdentityAgent=none",
    ]);
    match askpass {
        Some(pw) => {
            let script = log_dir().join("ssh/askpass.sh");
            fs::create_dir_all(log_dir().join("ssh")).map_err(|e| e.to_string())?;
            fs::write(&script, format!("#!/bin/sh\necho '{pw}'\n")).map_err(|e| e.to_string())?;
            sh(Command::new("chmod").arg("700").arg(&script))?;
            cmd.args([
                "-o",
                "PubkeyAuthentication=no",
                "-o",
                "PreferredAuthentications=password",
            ])
            .env("SSH_ASKPASS", &script)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", ":0");
        }
        None => {
            cmd.args(["-o", "BatchMode=yes", "-i"]).arg(ssh_key()?);
        }
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh: {e}"))?;
    let mut input = child.stdin.take().unwrap();
    for line in stdin {
        std::thread::sleep(Duration::from_millis(1500));
        let _ = input.write_all(line.as_bytes());
        let _ = input.flush();
    }
    if !stdin.is_empty() {
        std::thread::sleep(Duration::from_millis(1500));
    }
    drop(input);
    // Never wait forever (a hung sshd once held a test for 14 hours).
    let start = Instant::now();
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if start.elapsed() > Duration::from_secs(180) {
            let _ = child.kill();
            return Err(format!("{tool} {args:?}: no answer in 180 s (killed)"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok((out.status.code().unwrap_or(-1), text))
}

pub(crate) fn ssh_expect(
    what: &str,
    args: &[&str],
    stdin: &[&str],
    pw: Option<&str>,
    want: &[&str],
) -> Result {
    let (_, out) = ssh_run(args, stdin, pw)?;
    match want.iter().find(|w| !out.contains(*w)) {
        None => {
            println!("ssh {what}: ok");
            Ok(())
        }
        Some(w) => {
            // Again with -vvv, kept whole in the log directory, for the report.
            let mut verbose = vec!["-vvv"];
            verbose.extend_from_slice(args);
            let (_, v) = ssh_run(&verbose, stdin, pw).unwrap_or_default();
            let _ = fs::write(log_dir().join(format!("ssh-{what}.log")), &v);
            let tail: Vec<&str> = v.lines().rev().take(25).collect();
            let msg = format!(
                "ssh {what}: no {w:?} in {out:?}; ssh -v ends:\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
            println!("{msg}");
            SSH_FAILURES.lock().unwrap().push(msg);
            Ok(())
        }
    }
}

/// SSH checks that failed: kept until the guest's sshd log is printed (`ssh_report`).
pub(crate) static SSH_FAILURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn ssh_report() -> Result {
    let f = SSH_FAILURES.lock().unwrap();
    if f.is_empty() {
        Ok(())
    } else {
        Err(f.join("\n\n"))
    }
}

/// Garbage to sshd: 40 connections, each with random bytes after the banner (or instead of
/// it); then a real login must still work.
pub(crate) fn ssh_garbage() -> Result {
    use std::io::{Read, Write};
    let mut seed = 0x5e05_u64;
    for i in 0..40 {
        let Ok(mut s) = std::net::TcpStream::connect("127.0.0.1:2222") else {
            continue;
        };
        let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
        if i % 2 == 0 {
            let _ = s.write_all(b"SSH-2.0-fuzz\r\n");
        }
        let mut junk = vec![0u8; 64 + (i * 97) % 2000];
        for b in junk.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *b = seed as u8;
        }
        let _ = s.write_all(&junk);
        let _ = s.read(&mut [0u8; 256]);
    }
    println!("ssh garbage: 40 connections sent");
    ssh_expect(
        "after garbage",
        &["root@127.0.0.1", "echo still-serving"],
        &[],
        None,
        &["still-serving"],
    )
}

/// the host's files for the SFTP checks.
pub(crate) fn sftp_dir() -> PathBuf {
    let d = log_dir().join("sftp");
    let _ = fs::create_dir_all(&d);
    d
}

pub(crate) fn sha256_file(p: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let data = fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Copies with scp, timed; `MB/s`.
pub(crate) fn scp_timed(from: &str, to: &str) -> Result<u64> {
    let start = Instant::now();
    let (code, out) = ssh_tool("scp", &["-q", from, to], &[], None)?;
    if code != 0 {
        return Err(format!("scp {from} {to}: {code} {out}"));
    }
    let us = start.elapsed().as_micros().max(1) as u64;
    Ok((SFTP_BIG as u64) * 1_000_000 / us / (1 << 20))
}

pub(crate) const SFTP_BIG: usize = 48 << 20;

/// 48 MiB of random bytes up to seOS's disk and back; the same bytes, and the speed.
pub(crate) fn sftp_big() -> Result {
    let d = sftp_dir();
    let (up, down) = (d.join("big"), d.join("big-back"));
    let mut data = vec![0u8; SFTP_BIG];
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    for b in data.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    fs::write(&up, &data).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&down);
    let mbps_up = scp_timed(&up.display().to_string(), "root@127.0.0.1:/root/big")?;
    let mbps_down = scp_timed("root@127.0.0.1:/root/big", &down.display().to_string())?;
    let (a, b) = (sha256_file(&up)?, sha256_file(&down)?);
    println!("METRIC sftp_upload_mbps={mbps_up}");
    println!("METRIC sftp_download_mbps={mbps_down}");
    if a != b {
        return Err(format!("scp round trip: {a} != {b}"));
    }
    println!("sftp: 48 MiB up ({mbps_up} MB/s) and back ({mbps_down} MB/s), same SHA-256");
    // the card's driver ends during a download (another SSH session restarts it, through
    // the same card): the session answers and the file arrives whole (TCP sends the lost frames).
    let _ = fs::remove_file(&down);
    let target = down.display().to_string();
    let copy = std::thread::spawn(move || scp_timed("root@127.0.0.1:/root/big", &target));
    std::thread::sleep(Duration::from_millis(500));
    let (code, out) = ssh_run(&["root@127.0.0.1", "svc restart nic0"], &[], None)?;
    let during = !copy.is_finished();
    if code != 0 || !out.contains("nic0 restarted") {
        return Err(format!("svc restart nic0 over SSH: {code} {out:?}"));
    }
    if !during {
        return Err("the download ended before nic0 restarted: nothing tested".into());
    }
    let mbps = copy.join().map_err(|_| "scp thread panicked")??;
    if sha256_file(&down)? != a {
        return Err("download through a nic restart: SHA-256 differs".into());
    }
    println!("sftp: 48 MiB down through a nic0 restart ({mbps} MB/s), same SHA-256");
    // the same through a crash of the card's driver (`kill nic`, test builds),
    // frames still coming in: the earlier VirtualBox case. init starts it again at once.
    let _ = fs::remove_file(&down);
    let target = down.display().to_string();
    let copy = std::thread::spawn(move || scp_timed("root@127.0.0.1:/root/big", &target));
    std::thread::sleep(Duration::from_millis(500));
    let (code, out) = ssh_run(
        &["root@127.0.0.1", "kill nic; echo kill-code=$?"],
        &[],
        None,
    )?;
    let during = !copy.is_finished();
    if code != 0 || !out.contains("kill-code=0") {
        return Err(format!("kill nic over SSH: {code} {out:?}"));
    }
    if !during {
        return Err("the download ended before nic was killed: nothing tested".into());
    }
    let mbps = copy.join().map_err(|_| "scp thread panicked")??;
    if sha256_file(&down)? != a {
        return Err("download through a nic crash: SHA-256 differs".into());
    }
    println!("sftp: 48 MiB down through a nic crash ({mbps} MB/s), same SHA-256");
    let _ = fs::remove_file(&up);
    let _ = fs::remove_file(&down);
    Ok(())
}

/// An `sftp -b` session: directories, put, ls, rename, get, removals.
pub(crate) fn sftp_batch() -> Result {
    let d = sftp_dir();
    fs::write(d.join("a.txt"), "hello over sftp\n").map_err(|e| e.to_string())?;
    let batch = d.join("batch");
    fs::write(
        &batch,
        format!(
            "mkdir /root/sd\ncd /root/sd\nput {a} a.txt\nls -l\nrename a.txt b.txt\nget b.txt {b}\nrm b.txt\ncd /root\nrmdir /root/sd\n",
            a = d.join("a.txt").display(),
            b = d.join("b.txt").display()
        ),
    )
    .map_err(|e| e.to_string())?;
    let b = batch.display().to_string();
    let (code, out) = ssh_tool("sftp", &["-b", &b, "root@127.0.0.1"], &[], None)?;
    let back = fs::read_to_string(d.join("b.txt")).unwrap_or_default();
    if code != 0 || !out.contains("a.txt") || back != "hello over sftp\n" {
        return Err(format!("sftp -b: {code} {out:?}, got back {back:?}"));
    }
    println!("sftp batch: ok");
    Ok(())
}

/// bob may not write into /root, but may into /tmp; /tmp holds 2 MiB (1 MiB fits, 3 do not).
pub(crate) fn sftp_permissions() -> Result {
    let d = sftp_dir();
    let (one, three) = (d.join("one"), d.join("three"));
    fs::write(&one, vec![7u8; 1 << 20]).map_err(|e| e.to_string())?;
    fs::write(&three, vec![7u8; 3 << 20]).map_err(|e| e.to_string())?;
    let one = one.display().to_string();
    let three = three.display().to_string();
    let (code, out) = ssh_tool(
        "scp",
        &["-q", &one, "bob@127.0.0.1:/root/x"],
        &[],
        Some("bob-pw"),
    )?;
    let mut errors = Vec::new();
    if code == 0 || !out.to_lowercase().contains("permission denied") {
        errors.push(format!("bob writing /root: {code} {out:?}"));
    }
    let (code, out) = ssh_tool(
        "scp",
        &["-q", &one, "bob@127.0.0.1:/tmp/one"],
        &[],
        Some("bob-pw"),
    )?;
    if code != 0 {
        errors.push(format!("bob writing /tmp: {code} {out:?}"));
    }
    let (code, out) = ssh_tool(
        "scp",
        &["-q", &three, "root@127.0.0.1:/tmp/three"],
        &[],
        None,
    )?;
    if code == 0 {
        errors.push(format!("3 MiB into a 2 MiB /tmp was accepted: {out:?}"));
    }
    if errors.is_empty() {
        println!("sftp permissions and /tmp limit: ok");
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// The key seOS's ssh-keygen made, read by the host's: its private file gives the same public
/// key, and the fingerprint the host computes is noted for `check_keygen`.
pub(crate) static KEYGEN_FP: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub(crate) fn keygen_check() -> Result {
    let d = sftp_dir();
    let (k, kp) = (d.join("gk"), d.join("gk.pub"));
    let _ = fs::remove_file(&k);
    let _ = fs::remove_file(&kp);
    for (from, to) in [
        ("root@127.0.0.1:/root/gk", &k),
        ("root@127.0.0.1:/root/gk.pub", &kp),
    ] {
        let (code, out) = ssh_tool("scp", &["-q", from, &to.display().to_string()], &[], None)?;
        if code != 0 {
            return Err(format!("scp {from}: {out}"));
        }
    }
    sh(Command::new("chmod").arg("600").arg(&k))?;
    let derived = stdout(Command::new("ssh-keygen").arg("-y").arg("-f").arg(&k))?;
    let public = fs::read_to_string(&kp).map_err(|e| e.to_string())?;
    let key_of = |l: &str| l.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    if key_of(&derived) != key_of(&public) {
        return Err(format!(
            "host ssh-keygen -y gives {derived:?}, seOS wrote {public:?}"
        ));
    }
    let fp = stdout(Command::new("ssh-keygen").arg("-l").arg("-f").arg(&kp))?;
    let fp = fp.split_whitespace().nth(1).unwrap_or("").to_string();
    println!("ssh-keygen: the host reads seOS's key ({fp})");
    *KEYGEN_FP.lock().unwrap() = fp;
    Ok(())
}

/// The fingerprint seOS's ssh-keygen printed is the host's.
pub(crate) fn check_keygen(out: &str) -> Result {
    let fp = KEYGEN_FP.lock().unwrap().clone();
    if fp.is_empty() || !out.contains(&fp) {
        return Err(format!(
            "ssh-keygen: seOS did not print the host's fingerprint {fp:?}"
        ));
    }
    Ok(())
}

/// Random bytes to the sftp subsystem, 30 times; sshd and sftp keep working.
pub(crate) fn sftp_garbage() -> Result {
    use std::io::Write;
    let mut x = 0x1234_5678_9abc_def0_u64;
    for i in 0..30 {
        let mut junk = vec![0u8; 64 + i * 523];
        for b in junk.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        if i % 3 == 0 && junk.len() > 9 {
            // A plausible packet: length, then a known type and an id; the rest random.
            let n = (junk.len() - 4) as u32;
            junk[..4].copy_from_slice(&n.to_be_bytes());
            junk[4] = [1u8, 3, 5, 6, 11, 12, 16][i % 7];
        }
        let mut child = Command::new("ssh")
            .args([
                "-p",
                "2222",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
            ])
            .args([
                "-o",
                "LogLevel=ERROR",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
            ])
            .args(["-o", "IdentityAgent=none", "-i"])
            .arg(ssh_key()?)
            .args(["-s", "root@127.0.0.1", "sftp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut input = child.stdin.take().unwrap();
        let _ = input.write_all(&junk);
        drop(input);
        let _ = child.wait();
    }
    println!("sftp garbage: 30 sessions sent");
    sftp_batch()
}
