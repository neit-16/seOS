//! `sshd` (ADR-33): the SSH server, a daemon under `svcmgr` (`/etc/services`), as root.
//! The protocol is `sunset`'s; its cryptography is RustCrypto. One process
//! serves every connection from one `poll` loop; each session gets a pseudo-terminal from `ui`
//! and a shell (or `shell -c command`) running as the user who logged in.
//!
//! - Host key: ed25519, made at the first start: `/etc/ssh/ssh_host_ed25519_key` (its 32-byte
//!   seed, root only) and `.pub` (OpenSSH's line, for `known_hosts`).
//! - Logins: a password (Argon2id, `/etc/users`, as `login`), or a key listed in the user's
//!   `~/.ssh/authorized_keys` (`ssh-ed25519 AAAA… comment`). 3 failed tries end the connection;
//!   each attempt goes to the system log. An account that must choose a new password is
//!   refused: that is done at the console.
//! - Ending: sunset 0.6 cannot close a channel or send an exit status from the server side, so
//!   when the shell ends `sshd` closes the connection (OpenSSH says "Connection … closed", and
//!   `ssh host cmd` does not get the command's exit code).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::net::SocketAddr;
use core::time::Duration;

use accounts::Account;
use libos::net::{TcpListener, TcpStream};
use libos::pty::Pty;
use libos::{Command, Error, PollFd, Stdio, fs, poll, println};
use sunset::{ChanData, ChanHandle, Event, PubKey, Runner, ServEvent, Server, SignKey};

libos::entry!(main);

const KEY: &str = "/etc/ssh/ssh_host_ed25519_key";
const PORT: u16 = 22;
const MAX_CONNS: usize = 8;
const MAX_TRIES: u32 = 3;

/// RustCrypto's random bytes (getrandom 0.4, `getrandom_backend="custom"`): `devices`'.
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom04::Error> {
    // SAFETY: getrandom passes a writable buffer of `len` bytes.
    let buf = unsafe { core::slice::from_raw_parts_mut(dest, len) };
    libos::random(buf).map_err(|_| getrandom04::Error::UNSUPPORTED)
}

fn main(args: libos::Args) -> i64 {
    let argv: Vec<&str> = args.iter().collect();
    // `/bin/ssh-keygen` is a stub for this binary: for every user.
    if argv
        .first()
        .is_some_and(|a| a.rsplit('/').next() == Some("ssh-keygen"))
    {
        return keygen(&argv[1..]);
    }
    if libos::ids().uid != 0 {
        libos::eprintln!("sshd: runs as root (svcmgr starts it at boot)");
        return 1;
    }
    let key = match host_key() {
        Ok(k) => k,
        Err(e) => {
            libos::eprintln!("sshd: host key: {e}");
            return 1;
        }
    };
    let listener = match TcpListener::bind(PORT) {
        Ok(l) => l,
        Err(e) => {
            libos::eprintln!("sshd: port {PORT}: {e:?}");
            return 1;
        }
    };
    let _ = listener.set_nonblocking(true);
    // The time since the machine started (its counter starts with it): the edge budget is
    // 1 s to a listening sshd.
    println!(
        "sshd: listening on port {PORT} ({} ms after start); host key {}",
        libos::now().as_millis(),
        public_line(&key)
    );
    let mut conns: Vec<Conn> = Vec::new();
    // A whole SFTP packet (32 KiB) and more in one pass.
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let mut fds = vec![PollFd::new(listener.source(), poll::READ)];
        // Which entry of `fds` is each connection's session output (pipes are read only when
        // this poll says so: no second look per read).
        let mut out_fd: Vec<Option<usize>> = Vec::new();
        for c in &conns {
            let mut ev = poll::READ;
            if c.runner.is_output_pending() {
                ev |= poll::WRITE;
            }
            fds.push(PollFd::new(c.tcp.source(), ev));
            if let Some(io) = &c.io
                && c.to_client.is_empty()
            {
                fds.push(PollFd::new(io.source(), poll::READ));
                out_fd.push(Some(fds.len() - 1));
            } else {
                out_fd.push(None);
            }
        }
        // While a shell runs, look twice a second whether it ended (no wait-without-blocking).
        let timeout = conns
            .iter()
            .any(|c| c.child.is_some() || c.closing.is_some() || c.ending)
            .then_some(Duration::from_millis(500));
        let _ = libos::poll(&mut fds, timeout);
        for (c, i) in conns.iter_mut().zip(&out_fd) {
            c.out_ready = i.is_some_and(|i| fds[i].ready & (poll::READ | poll::HUP) != 0);
        }
        loop {
            match listener.accept() {
                Ok((tcp, peer)) if conns.len() < MAX_CONNS => {
                    let _ = tcp.set_nonblocking(true);
                    println!("sshd: connection from {peer}");
                    conns.push(Conn::new(tcp, peer));
                }
                Ok((_, peer)) => println!("sshd: {peer}: too many connections"),
                Err(Error::WouldBlock) => break,
                // The listening socket is gone (`net` started again): svcmgr starts sshd again.
                Err(e) => {
                    libos::eprintln!("sshd: accept: {e:?}; ending");
                    return 1;
                }
            }
        }
        for c in conns.iter_mut() {
            c.service(&key, &mut buf);
        }
        conns.retain(|c| !c.gone);
    }
}

/// The host key: its seed from the key file, or a new one saved there first.
fn host_key() -> Result<SignKey, String> {
    if let Ok(seed) = fs::read(KEY)
        && let Ok(seed) = <[u8; 32]>::try_from(seed.as_slice())
    {
        return Ok(SignKey::Ed25519(ed25519_dalek::SigningKey::from_bytes(
            &seed,
        )));
    }
    let mut seed = [0u8; 32];
    libos::random(&mut seed).map_err(|e| format!("random: {e:?}"))?;
    let _ = fs::create_dir("/etc/ssh");
    let mut f = fs::File::create(KEY).map_err(|e| format!("{KEY}: {e:?}"))?;
    fs::chmod(KEY, 0o600).map_err(|e| format!("{KEY}: {e:?}"))?;
    f.write_all(&seed).map_err(|e| format!("{KEY}: {e:?}"))?;
    let key = SignKey::Ed25519(ed25519_dalek::SigningKey::from_bytes(&seed));
    let host = libos::sys::hostname().unwrap_or_else(|_| "seos".into());
    let line = format!("{} root@{host}\n", public_line(&key));
    let _ = fs::write(&format!("{KEY}.pub"), line.as_bytes());
    println!("sshd: made a new host key");
    Ok(key)
}

/// `ssh-ed25519 <base64 of the key blob>`, as in `known_hosts` and `authorized_keys`.
fn public_line(key: &SignKey) -> String {
    match key.pubkey() {
        PubKey::Ed25519(k) => format!("ssh-ed25519 {}", base64(&blob(&k.key.0))),
        _ => String::from("?"),
    }
}

/// The SSH wire form of an ed25519 public key: string "ssh-ed25519", string key.
fn blob(key: &[u8; 32]) -> Vec<u8> {
    let mut b = Vec::new();
    for part in [&b"ssh-ed25519"[..], &key[..]] {
        b.extend_from_slice(&(part.len() as u32).to_be_bytes());
        b.extend_from_slice(part);
    }
    b
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(data: &[u8]) -> String {
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() {
                B64[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    s
}

fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes().take_while(|&c| c != b'=') {
        let v = B64.iter().position(|&b| b == c)? as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The ed25519 keys in a user's `~/.ssh/authorized_keys`.
fn authorized_keys(a: &Account) -> Vec<[u8; 32]> {
    let path = format!("{}/.ssh/authorized_keys", a.home.trim_end_matches('/'));
    let text = fs::read_to_string(&path).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next()? == "ssh-ed25519").then_some(())?;
            let b = unbase64(w.next()?)?;
            // string "ssh-ed25519" (4 + 11 bytes), then string key (4 + 32).
            (b.len() == 51 && b[..15] == blob(&[0; 32])[..15]).then(|| b[19..51].try_into().ok())?
        })
        .collect()
}

/// One client connection.
struct Conn {
    tcp: TcpStream,
    peer: SocketAddr,
    runner: Runner<'static, Server>,
    /// Bytes from the client the runner has not taken yet.
    pending: Vec<u8>,
    /// Logged in (after `Authenticated`), and the account a key was accepted for.
    user: Option<Account>,
    key_user: Option<Account>,
    tries: u32,
    chan: Option<ChanHandle>,
    io: Option<Io>,
    child: Option<libos::Pid>,
    /// Output of the session not yet taken by the channel (newlines already as CR LF).
    to_client: Vec<u8>,
    last: u8,
    /// The shell ended: send what is left, then close.
    ending: bool,
    /// The client sent the end of its input.
    input_eof: bool,
    done: bool,
    /// Why it closed (the log).
    why: String,
    /// Bytes the session printed.
    sent: u64,
    /// When our side was shut (lingering for the client to close), and when it is over.
    closing: Option<Duration>,
    gone: bool,
    /// The shell's exit code, once it ended.
    exit: Option<u32>,
    /// The last poll saw the session's output pipe readable.
    out_ready: bool,
    /// Session bytes the channel took; bytes written to TCP (the log).
    chan_bytes: u64,
    tcp_bytes: u64,
}

const LINGER: Duration = Duration::from_secs(3);

impl Conn {
    fn new(tcp: TcpStream, peer: SocketAddr) -> Conn {
        Conn {
            tcp,
            peer,
            runner: Runner::new_server_owned(),
            pending: Vec::new(),
            user: None,
            key_user: None,
            tries: 0,
            chan: None,
            io: None,
            child: None,
            to_client: Vec::new(),
            last: 0,
            ending: false,
            input_eof: false,
            done: false,
            why: String::from("the client left"),
            sent: 0,
            closing: None,
            gone: false,
            exit: None,
            out_ready: false,
            chan_bytes: 0,
            tcp_bytes: 0,
        }
    }

    fn service(&mut self, key: &SignKey, buf: &mut [u8]) {
        // Closing: the FIN is sent; wait for the client to close its side (it has read
        // everything then), or give up after LINGER.
        if let Some(since) = self.closing {
            let gone = !matches!(self.tcp.read(buf), Err(Error::WouldBlock));
            if gone || libos::now() - since > LINGER {
                self.gone = true;
            }
            return;
        }
        for _ in 0..64 {
            if self.done {
                break;
            }
            let moved = self.take_input(buf) | self.events(key) | self.session(buf);
            self.send_output();
            if !moved {
                break;
            }
        }
        // The session is finished (CLOSE sent) and its packets are out: close our side.
        if self.ending && !self.runner.is_output_pending() {
            self.done = true;
        }
        if self.done {
            self.close();
        }
    }

    /// Client bytes into the runner; whether any moved.
    fn take_input(&mut self, buf: &mut [u8]) -> bool {
        if self.pending.is_empty() {
            match self.tcp.read(buf) {
                Ok(0) => {
                    self.done = true;
                    return false;
                }
                Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                Err(Error::WouldBlock) => return false,
                Err(e) => {
                    self.why = format!("read: {e:?}");
                    self.done = true;
                    return false;
                }
            }
        }
        if !self.runner.is_input_ready() {
            return false;
        }
        match self.runner.input(&self.pending) {
            Ok(n) => {
                self.pending.drain(..n);
                n > 0
            }
            Err(e) => {
                self.why = format!("protocol: {e:?}");
                self.done = true;
                false
            }
        }
    }

    /// The runner's events; whether there were any.
    fn events(&mut self, key: &SignKey) -> bool {
        let mut any = false;
        for _ in 0..32 {
            let Conn {
                runner,
                peer,
                user,
                key_user,
                tries,
                chan,
                io,
                child,
                done,
                ..
            } = self;
            let ev = match runner.progress() {
                Ok(ev) => ev,
                Err(e) => {
                    println!("sshd: {peer}: {e:?}");
                    *done = true;
                    return any;
                }
            };
            let serv = match ev {
                Event::None => return any,
                Event::Progressed => {
                    any = true;
                    continue;
                }
                Event::Cli(_) => continue,
                Event::Serv(s) => s,
            };
            any = true;
            let r = match serv {
                ServEvent::Hostkeys(h) => h.hostkeys(&[key]),
                ServEvent::FirstAuth(mut a) => a.set_auth_methods(true, true),
                ServEvent::PasswordAuth(a) => {
                    let name = a.username().unwrap_or("").to_string();
                    let account = accounts::load().into_iter().find(|x| x.name == name);
                    let pw = a.password().unwrap_or("");
                    let why = match &account {
                        None => Err("no such account"),
                        Some(x) if x.flags.contains("change") => Err("must change the password"),
                        Some(x) => accounts::check(&x.hash, pw),
                    };
                    let ok = why == Ok(true);
                    if let Err(w) = why {
                        println!("sshd: {peer}: password for {name}: {w}");
                    }
                    if ok {
                        println!("sshd: {peer}: password accepted for {name}");
                        *user = account;
                        a.allow()
                    } else {
                        *tries += 1;
                        accounts::audit(format_args!(
                            "sshd: failed password for {name:?} from {peer}"
                        ));
                        if *tries >= MAX_TRIES {
                            println!("sshd: {peer}: {MAX_TRIES} failed tries; closed");
                            *done = true;
                        }
                        a.reject()
                    }
                }
                ServEvent::PubkeyAuth(a) => {
                    let name = a.username().unwrap_or("").to_string();
                    let offered = match a.pubkey() {
                        Ok(PubKey::Ed25519(k)) => Some(k.key.0),
                        _ => None,
                    };
                    let account = accounts::load().into_iter().find(|x| x.name == name);
                    match (account, offered) {
                        (Some(acc), Some(k)) if authorized_keys(&acc).contains(&k) => {
                            *key_user = Some(acc);
                            a.allow()
                        }
                        _ => a.reject(),
                    }
                }
                ServEvent::Authenticated => {
                    if user.is_none() {
                        *user = key_user.take();
                    }
                    if let Some(u) = user.as_ref() {
                        println!("sshd: {} logged in from {peer}", u.name);
                        accounts::audit(format_args!(
                            "sshd: {} (uid {}) from {peer}",
                            u.name, u.uid
                        ));
                    }
                    Ok(())
                }
                ServEvent::OpenSession(s) if user.is_some() && chan.is_none() => {
                    s.accept().map(|c| *chan = Some(c))
                }
                ServEvent::OpenSession(s) => {
                    s.reject(sunset::ChanFail::SSH_OPEN_ADMINISTRATIVELY_PROHIBITED)
                }
                // Every session gets a pseudo-terminal, asked for or not (`ssh host cmd`).
                ServEvent::SessionPty(p) => p.succeed(),
                ServEvent::SessionShell(r) if child.is_none() => match start(user.as_ref(), None) {
                    Ok((p, pid)) => {
                        (*io, *child) = (Some(Io::Pty(p)), Some(pid));
                        r.succeed()
                    }
                    Err(e) => {
                        println!("sshd: {peer}: cannot start the shell: {e:?}");
                        r.fail()
                    }
                },
                ServEvent::SessionExec(r) if child.is_none() => {
                    let command = r.command().unwrap_or("").to_string();
                    println!("sshd: {peer}: exec {command:?}");
                    match start(user.as_ref(), Some(&command)) {
                        Ok((p, pid)) => {
                            (*io, *child) = (Some(Io::Pty(p)), Some(pid));
                            r.succeed()
                        }
                        Err(_) => r.fail(),
                    }
                }
                ServEvent::SessionShell(r) => r.fail(),
                ServEvent::SessionExec(r) => r.fail(),
                // SFTP: `sftp-server` as the user, on two pipes.
                ServEvent::SessionSubsystem(r)
                    if child.is_none() && r.command().is_ok_and(|c| c == "sftp") =>
                {
                    match start_sftp(user.as_ref()) {
                        Ok((pipes, pid)) => {
                            println!("sshd: {peer}: sftp");
                            (*io, *child) = (Some(pipes), Some(pid));
                            r.succeed()
                        }
                        Err(e) => {
                            println!("sshd: {peer}: cannot start sftp-server: {e:?}");
                            r.fail()
                        }
                    }
                }
                ServEvent::SessionSubsystem(r) => r.fail(),
                ServEvent::SessionEnv(e) => e.fail(),
                ServEvent::Defunct => {
                    println!("sshd: {peer}: session defunct");
                    *done = true;
                    Ok(())
                }
                ServEvent::PollAgain => Ok(()),
            };
            if let Err(e) = r {
                println!("sshd: {peer}: {e:?}");
                *done = true;
                return any;
            }
        }
        any
    }

    /// Between the channel and the pseudo-terminal; whether anything moved.
    fn session(&mut self, buf: &mut [u8]) -> bool {
        let (Some(ch), Some(io)) = (self.chan.as_ref(), self.io.as_mut()) else {
            return false;
        };
        let crlf = io.terminal();
        let mut moved = false;
        // Typed by the client. Its end of input (`ssh host cmd` with nothing to send) is not
        // the end of the session: the command's output still comes.
        while !self.input_eof {
            match self.runner.read_channel(ch, ChanData::Normal, buf) {
                Ok(0) => break,
                Ok(n) => {
                    io.write(&buf[..n]);
                    moved = true;
                }
                Err(sunset::Error::ChannelEOF) => {
                    self.input_eof = true;
                    io.end_input();
                }
                Err(e) => {
                    self.why = format!("channel: {e:?}");
                    self.done = true;
                    return moved;
                }
            }
        }
        // Printed by the session; a lone LF becomes CR LF, as a Unix terminal's output does.
        if self.to_client.is_empty() {
            let n = io.read(buf, self.out_ready);
            self.out_ready = false;
            push_out(
                &mut self.to_client,
                &mut self.last,
                &mut self.sent,
                &buf[..n],
                crlf,
            );
        }
        if !self.to_client.is_empty() {
            match self
                .runner
                .write_channel(ch, ChanData::Normal, &self.to_client)
            {
                Ok(n) => {
                    self.to_client.drain(..n);
                    self.chan_bytes += n as u64;
                    moved |= n > 0;
                }
                Err(sunset::Error::NoRoom { .. }) | Err(sunset::Error::BusySend { .. }) => {}
                Err(e) => {
                    self.why = format!("channel write: {e:?}");
                    self.done = true;
                }
            }
        }
        if let Some(pid) = self.child
            && !alive(pid)
        {
            // Its exit code is in init's list (and leaves it now).
            let code = match libos::wait(pid) {
                Ok(c) if (0..=255).contains(&c) => c as u32,
                _ => 255,
            };
            self.exit = Some(code);
            self.child = None;
            moved = true;
        }
        // Ended, and everything it printed sent: exit-status, EOF and CLOSE (sunset patched,
        // docs/deps.md); the client closes the connection then.
        let more = self.exit.is_some()
            && !self.ending
            && self.to_client.is_empty()
            // Not `ready`: an ended program's pipe may be empty, and a read would wait forever
            // (sshd holds its write end).
            && match io.read(buf, false) {
                0 => false,
                n => {
                    push_out(
                        &mut self.to_client,
                        &mut self.last,
                        &mut self.sent,
                        &buf[..n],
                        crlf,
                    );
                    true
                }
            };
        if let Some(code) = self.exit
            && !self.ending
            && self.to_client.is_empty()
            && !more
        {
            if let Err(e) = self.runner.finish_session(ch, code) {
                self.why = format!("finish: {e:?}");
                self.done = true;
            }
            self.ending = true;
            self.why = format!("the session ended (exit {code})");
            moved = true;
        }
        if self.runner.is_channel_closed(ch) && !self.ending {
            self.why = String::from("the client closed the session");
            self.done = true;
        }
        moved
    }

    /// The runner's output to the client.
    fn send_output(&mut self) {
        loop {
            let out = self.runner.output_buf();
            if out.is_empty() {
                return;
            }
            match self.tcp.write(out) {
                Ok(n) => {
                    self.tcp_bytes += n as u64;
                    self.runner.consume_output(n)
                }
                Err(Error::WouldBlock) => return,
                Err(e) => {
                    self.why = format!("write: {e:?}");
                    self.done = true;
                    return;
                }
            }
        }
    }

    fn close(&mut self) {
        if let Some(pid) = self.child.take() {
            let _ = libos::sys::kill(pid);
            let _ = libos::wait(pid);
        }
        self.io = None;
        // Only our side: dropping the socket now could lose what `net` has not sent yet.
        let _ = self.tcp.shutdown(libos::net::Shutdown::Write);
        self.closing = Some(libos::now());
        println!(
            "sshd: {} closed: {} ({} bytes from the session, {} into the channel, {} sent)",
            self.peer, self.why, self.sent, self.chan_bytes, self.tcp_bytes
        );
    }
}

/// A shell (or `shell -c command`) on a new pseudo-terminal, as the user.
fn start(user: Option<&Account>, command: Option<&str>) -> libos::Result<(Pty, libos::Pid)> {
    let u = user.ok_or(Error::NotPermitted)?;
    let pty = Pty::open(u.uid)?;
    let home = if fs::metadata(&u.home).is_ok() {
        u.home.as_str()
    } else {
        "/"
    };
    let env: Vec<(String, String)> = [
        ("PATH", abi::PATH),
        ("HOME", home),
        ("USER", u.name.as_str()),
        ("TERM", "xterm"),
    ]
    .iter()
    .map(|&(k, v)| (k.into(), v.into()))
    .collect();
    let mut cmd = Command::new("/bin/shell");
    if let Some(c) = command {
        cmd.arg("-c").arg(c);
    }
    let pid = cmd
        .user(u.uid, u.gid)
        .cwd(home)
        .envs(env)
        .tty(pty.tty())
        .stdin(Stdio::Console)
        .stdout(Stdio::Console)
        .stderr(Stdio::Console)
        .spawn()?;
    Ok((pty, pid))
}

/// Whether process `pid` still runs.
fn alive(pid: libos::Pid) -> bool {
    let mut procs = [abi::ProcInfo::default(); 128];
    let n = libos::sys::ps(&mut procs).unwrap_or(0);
    procs[..n].iter().any(|p| p.pid == pid)
}

/// Output of the session, for the channel; on a terminal a lone LF becomes CR LF, as a Unix
/// terminal's output does (`crlf`); SFTP's bytes go as they are.
fn push_out(to: &mut Vec<u8>, last: &mut u8, sent: &mut u64, data: &[u8], crlf: bool) {
    *sent += data.len() as u64;
    if !crlf {
        to.extend_from_slice(data);
        return;
    }
    for &b in data {
        if b == b'\n' && *last != b'\r' {
            to.push(b'\r');
        }
        to.push(b);
        *last = b;
    }
}

/// Where a session's bytes go: a pseudo-terminal (shell, `exec`), or `sftp-server`'s pipes.
enum Io {
    Pty(Pty),
    Pipes {
        /// To its stdin; dropped at the client's end of input, so it reads the end.
        to: Option<fs::File>,
        /// From its stdout.
        from: fs::File,
        /// Its own ends, kept until it ends (it takes them over when it starts).
        _theirs: (fs::File, fs::File),
    },
}

impl Io {
    fn terminal(&self) -> bool {
        matches!(self, Io::Pty(_))
    }

    fn source(&self) -> libos::Source {
        match self {
            Io::Pty(p) => p.source(),
            Io::Pipes { from, .. } => from.source(),
        }
    }

    fn write(&mut self, data: &[u8]) {
        match self {
            Io::Pty(p) => {
                let _ = p.write(data);
            }
            // shortcut: blocks while the pipe is full; sftp-server answers each request at once.
            Io::Pipes { to: Some(f), .. } => {
                let _ = f.write_all(data);
            }
            Io::Pipes { to: None, .. } => {}
        }
    }

    /// What it printed, without waiting (0: nothing now). A pipe is read only when `ready`
    /// (the main poll saw data), else it is looked at first.
    fn read(&mut self, buf: &mut [u8], ready: bool) -> usize {
        match self {
            Io::Pty(p) => p.read(buf).unwrap_or(0),
            Io::Pipes { from, .. } => {
                let ready = ready || {
                    let mut fds = [PollFd::new(from.source(), poll::READ)];
                    matches!(libos::poll(&mut fds, Some(Duration::ZERO)), Ok(n) if n > 0)
                };
                if ready {
                    from.read(buf).unwrap_or(0)
                } else {
                    0
                }
            }
        }
    }

    fn end_input(&mut self) {
        if let Io::Pipes { to, .. } = self {
            *to = None;
        }
    }
}

/// `sftp-server` as the user, on two new pipes.
fn start_sftp(user: Option<&Account>) -> libos::Result<(Io, libos::Pid)> {
    let u = user.ok_or(Error::NotPermitted)?;
    let (their_in, to) = fs::pipe()?;
    let (from, their_out) = fs::pipe()?;
    let home = if fs::metadata(&u.home).is_ok() {
        u.home.as_str()
    } else {
        "/"
    };
    let pid = Command::new("/bin/sftp-server")
        .user(u.uid, u.gid)
        .cwd(home)
        .envs(alloc::vec![
            ("HOME".into(), home.into()),
            ("USER".into(), u.name.clone())
        ])
        .stdin(Stdio::Handle(their_in.handle()))
        .stdout(Stdio::Handle(their_out.handle()))
        .focus(false)
        .spawn()?;
    Ok((
        Io::Pipes {
            to: Some(to),
            from,
            _theirs: (their_in, their_out),
        },
        pid,
    ))
}

const KEYGEN_USAGE: &str =
    "ssh-keygen [-t ed25519] [-f file] [-C comment] [-N ''] | ssh-keygen -l -f file.pub";

/// `ssh-keygen`: a new ed25519 key in OpenSSH's files (`openssh-key-v1`, no
/// passphrase; `.pub` beside it), and its SHA256 fingerprint; `-l` prints a `.pub`'s.
fn keygen(args: &[&str]) -> i64 {
    let mut opts: Vec<(&str, &str)> = Vec::new();
    let mut list = false;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-l" => list = true,
            f @ ("-t" | "-f" | "-C" | "-N") if i + 1 < args.len() => {
                opts.push((f, args[i + 1]));
                i += 1;
            }
            _ => {
                libos::eprintln!("usage: {KEYGEN_USAGE}");
                return 2;
            }
        }
        i += 1;
    }
    let opt = |f: &str| opts.iter().find(|o| o.0 == f).map(|o| o.1);
    if opt("-t").is_some_and(|t| t != "ed25519") {
        libos::eprintln!("ssh-keygen: only ed25519 keys");
        return 1;
    }
    if opt("-N").is_some_and(|p| !p.is_empty()) {
        libos::eprintln!("ssh-keygen: passphrases are not supported yet (use -N '')");
        return 1;
    }
    let home = libos::var("HOME").unwrap_or("/");
    let default = format!("{}/.ssh/id_ed25519", home.trim_end_matches('/'));
    let file = opt("-f").map_or(default, String::from);
    if list {
        let path = if file.ends_with(".pub") {
            file
        } else {
            format!("{file}.pub")
        };
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut w = text.split_whitespace();
        return match (w.next(), w.next().and_then(unbase64)) {
            (Some("ssh-ed25519"), Some(b)) => {
                println!(
                    "256 {} {} (ED25519)",
                    fingerprint(&b),
                    w.collect::<Vec<_>>().join(" ")
                );
                0
            }
            _ => {
                libos::eprintln!("ssh-keygen: {path}: not an ed25519 public key");
                1
            }
        };
    }
    if fs::metadata(&file).is_ok() {
        libos::eprintln!("ssh-keygen: {file} exists; remove it first");
        return 1;
    }
    let user = libos::var("USER").unwrap_or("root");
    let host = libos::sys::hostname().unwrap_or_else(|_| "seos".into());
    let comment = opt("-C").map_or_else(|| format!("{user}@{host}"), String::from);
    let mut seed = [0u8; 32];
    if libos::random(&mut seed).is_err() {
        libos::eprintln!("ssh-keygen: no random numbers");
        return 1;
    }
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let public: [u8; 32] = key.verifying_key().to_bytes();
    let pub_blob = blob(&public);
    // The private section: two equal check words, the key, the comment, padding to 8.
    let mut check = [0u8; 4];
    let _ = libos::random(&mut check);
    let mut private = Vec::new();
    private.extend_from_slice(&check);
    private.extend_from_slice(&check);
    for part in [
        &b"ssh-ed25519"[..],
        &public[..],
        &[&seed[..], &public[..]].concat()[..],
        comment.as_bytes(),
    ] {
        private.extend_from_slice(&(part.len() as u32).to_be_bytes());
        private.extend_from_slice(part);
    }
    let mut pad = 1u8;
    while private.len() % 8 != 0 {
        private.push(pad);
        pad += 1;
    }
    let mut body = b"openssh-key-v1\0".to_vec();
    for part in [&b"none"[..], &b"none"[..], &b""[..]] {
        body.extend_from_slice(&(part.len() as u32).to_be_bytes());
        body.extend_from_slice(part);
    }
    body.extend_from_slice(&1u32.to_be_bytes());
    for part in [&pub_blob[..], &private[..]] {
        body.extend_from_slice(&(part.len() as u32).to_be_bytes());
        body.extend_from_slice(part);
    }
    let b64 = base64(&body);
    let mut armored = String::from("-----BEGIN OPENSSH PRIVATE KEY-----\n");
    for line in b64.as_bytes().chunks(70) {
        armored.push_str(core::str::from_utf8(line).unwrap_or(""));
        armored.push('\n');
    }
    armored.push_str("-----END OPENSSH PRIVATE KEY-----\n");
    if let Some((dir, _)) = file.rsplit_once('/')
        && !dir.is_empty()
        && fs::metadata(dir).is_err()
    {
        let _ = fs::create_dir(dir);
        let _ = fs::chmod(dir, 0o700);
    }
    let saved = fs::File::create(&file).and_then(|mut f| {
        fs::chmod(&file, 0o600)?;
        f.write_all(armored.as_bytes())
    });
    if let Err(e) = saved {
        libos::eprintln!("ssh-keygen: {file}: {e:?}");
        return 1;
    }
    let line = format!("ssh-ed25519 {} {comment}\n", base64(&pub_blob));
    if let Err(e) = fs::write(&format!("{file}.pub"), line.as_bytes()) {
        libos::eprintln!("ssh-keygen: {file}.pub: {e:?}");
        return 1;
    }
    println!("Your identification has been saved in {file}");
    println!("Your public key has been saved in {file}.pub");
    println!("The key fingerprint is:");
    println!("{} {comment}", fingerprint(&pub_blob));
    0
}

/// OpenSSH's `SHA256:` fingerprint: base64 of the blob's SHA-256, no padding.
fn fingerprint(blob: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(blob);
    format!("SHA256:{}", base64(&digest).trim_end_matches('='))
}
