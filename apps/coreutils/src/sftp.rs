//! `sftp-server`: SFTP version 3 (draft-ietf-secsh-filexfer-02, what OpenSSH speaks)
//! on stdin and stdout. `sshd` starts it for the `sftp` subsystem as the user who logged in,
//! so `fs` checks every access as for any program of theirs. OpenSSH's `scp` (9 and later) and
//! `sftp` use it.
//!
//! Supported: open, close, read, write, stat/lstat/fstat, setstat/fsetstat (permissions only;
//! times and owners are ignored), opendir/readdir, remove, mkdir, rmdir, realpath, rename.
//! Links are not: seOS's file systems have none.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use libos::fs::{self, File, Kind};
use libos::{Error, eprintln};

const INIT: u8 = 1;
const VERSION: u8 = 2;
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const LSTAT: u8 = 7;
const FSTAT: u8 = 8;
const SETSTAT: u8 = 9;
const FSETSTAT: u8 = 10;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const MKDIR: u8 = 14;
const RMDIR: u8 = 15;
const REALPATH: u8 = 16;
const STAT: u8 = 17;
const RENAME: u8 = 18;
const STATUS: u8 = 101;
const HANDLE: u8 = 102;
const DATA: u8 = 103;
const NAME: u8 = 104;
const ATTRS: u8 = 105;

const OK: u32 = 0;
const EOF: u32 = 1;
const NO_SUCH_FILE: u32 = 2;
const PERMISSION_DENIED: u32 = 3;
const FAILURE: u32 = 4;
const BAD_MESSAGE: u32 = 5;
const OP_UNSUPPORTED: u32 = 8;

const ATTR_SIZE: u32 = 1;
const ATTR_UIDGID: u32 = 2;
const ATTR_PERMISSIONS: u32 = 4;
const ATTR_ACMODTIME: u32 = 8;

const P_READ: u32 = 1;
const P_WRITE: u32 = 2;
const P_APPEND: u32 = 4;
const P_CREAT: u32 = 8;
const P_TRUNC: u32 = 0x10;
const P_EXCL: u32 = 0x20;

/// Largest packet accepted (OpenSSH sends at most 256 KiB).
const MAX_PACKET: usize = 256 << 10;
/// Largest read answered at once.
const MAX_READ: usize = 64 << 10;
const MAX_HANDLES: usize = 64;

/// What a handle refers to.
enum Open {
    /// A file, and where its position is (a request at that offset needs no seek).
    File(File, u64),
    /// A directory: its path, and whether its entries were sent.
    Dir(String, bool),
}

pub fn run(_args: &[&str]) -> i64 {
    let mut handles: Vec<Option<Open>> = Vec::new();
    let mut input: Vec<u8> = Vec::new();
    let mut buf = alloc::vec![0u8; 64 << 10];
    loop {
        // A whole packet: its length, then its bytes.
        while input.len() < 4 || input.len() < 4 + be32(&input[..4]) as usize {
            if input.len() >= 4 && be32(&input[..4]) as usize > MAX_PACKET {
                eprintln!("sftp-server: packet too large");
                return 1;
            }
            match libos::read_stdin(&mut buf) {
                Ok(0) | Err(_) => return 0,
                Ok(n) => input.extend_from_slice(&buf[..n]),
            }
        }
        let len = be32(&input[..4]) as usize;
        let packet: Vec<u8> = input.drain(..4 + len).skip(4).collect();
        let reply = handle(&packet, &mut handles);
        if !reply.is_empty() && libos::write_stdout(&reply).is_err() {
            return 0;
        }
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Reads fields of a request.
struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Option<u8> {
        let (&v, rest) = self.b.split_first()?;
        self.b = rest;
        Some(v)
    }
    fn u32(&mut self) -> Option<u32> {
        let v = be32(self.b.get(..4)?);
        self.b = &self.b[4..];
        Some(v)
    }
    fn u64(&mut self) -> Option<u64> {
        Some((self.u32()? as u64) << 32 | self.u32()? as u64)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        let v = self.b.get(..n)?;
        self.b = &self.b[n..];
        Some(v)
    }
    fn text(&mut self) -> Option<String> {
        Some(String::from_utf8_lossy(self.bytes()?).into_owned())
    }
    /// ATTRS: the permission bits, if given (the rest is read past).
    fn attrs(&mut self) -> Option<Option<u32>> {
        let flags = self.u32()?;
        if flags & ATTR_SIZE != 0 {
            self.u64()?;
        }
        if flags & ATTR_UIDGID != 0 {
            self.u32()?;
            self.u32()?;
        }
        let perm = if flags & ATTR_PERMISSIONS != 0 {
            Some(self.u32()?)
        } else {
            None
        };
        if flags & ATTR_ACMODTIME != 0 {
            self.u32()?;
            self.u32()?;
        }
        Some(perm)
    }
}

/// Builds a reply.
struct Out {
    b: Vec<u8>,
}

impl Out {
    fn new(kind: u8, id: u32) -> Out {
        let mut o = Out {
            b: alloc::vec![0, 0, 0, 0, kind],
        };
        o.u32(id);
        o
    }
    fn u32(&mut self, v: u32) {
        self.b.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.b.extend_from_slice(&v.to_be_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.b.extend_from_slice(v);
    }
    fn attrs(&mut self, size: u64, uid: u32, gid: u32, perm: u16, dir: bool, mtime: u64) {
        self.u32(ATTR_SIZE | ATTR_UIDGID | ATTR_PERMISSIONS | ATTR_ACMODTIME);
        self.u64(size);
        self.u32(uid);
        self.u32(gid);
        self.u32(perm as u32 | if dir { 0o040000 } else { 0o100000 });
        self.u32(mtime as u32);
        self.u32(mtime as u32);
    }
    fn done(mut self) -> Vec<u8> {
        let n = (self.b.len() - 4) as u32;
        self.b[..4].copy_from_slice(&n.to_be_bytes());
        self.b
    }
}

fn status(id: u32, code: u32) -> Vec<u8> {
    let mut o = Out::new(STATUS, id);
    o.u32(code);
    let msg = match code {
        OK => "Success",
        EOF => "End of file",
        NO_SUCH_FILE => "No such file",
        PERMISSION_DENIED => "Permission denied",
        BAD_MESSAGE => "Bad message",
        OP_UNSUPPORTED => "Operation unsupported",
        _ => "Failure",
    };
    o.bytes(msg.as_bytes());
    o.bytes(b"en");
    o.done()
}

fn code(e: Error) -> u32 {
    match e {
        Error::NotFound => NO_SUCH_FILE,
        Error::NotPermitted => PERMISSION_DENIED,
        _ => FAILURE,
    }
}

/// An absolute path without `.` and `..` (REALPATH).
fn normal(path: &str) -> String {
    let abs = libos::absolute(if path.is_empty() { "." } else { path });
    let mut parts: Vec<&str> = Vec::new();
    for p in abs.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

fn stat_reply(id: u32, path: &str) -> Vec<u8> {
    match fs::metadata(path) {
        Ok(m) => {
            let mut o = Out::new(ATTRS, id);
            o.attrs(m.size, m.uid, m.gid, m.perm, m.is_dir(), m.mtime);
            o.done()
        }
        Err(e) => status(id, code(e)),
    }
}

/// `ls -l`'s line, which `sftp`'s `ls -l` shows.
fn long_name(name: &str, e: &fs::DirEntry) -> String {
    let mut perm = String::from(if e.kind == Kind::Dir { "d" } else { "-" });
    for shift in [6, 3, 0] {
        let bits = (e.perm >> shift) & 7;
        perm.push(if bits & 4 != 0 { 'r' } else { '-' });
        perm.push(if bits & 2 != 0 { 'w' } else { '-' });
        perm.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    format!("{perm}    1 {:<8} {:<8} {:>8} {name}", e.uid, e.gid, e.size)
}

fn handle(packet: &[u8], handles: &mut Vec<Option<Open>>) -> Vec<u8> {
    let mut r = Reader { b: packet };
    let Some(kind) = r.u8() else {
        return Vec::new();
    };
    if kind == INIT {
        let mut o = Out {
            b: alloc::vec![0, 0, 0, 0, VERSION],
        };
        o.u32(3);
        return o.done();
    }
    let Some(id) = r.u32() else {
        return Vec::new();
    };
    request(kind, id, &mut r, handles).unwrap_or_else(|| status(id, BAD_MESSAGE))
}

/// A handle's number from its 4-byte string.
fn handle_of(r: &mut Reader) -> Option<usize> {
    let h = r.bytes()?;
    (h.len() == 4).then(|| be32(h) as usize)
}

fn new_handle(handles: &mut Vec<Option<Open>>, open: Open) -> Option<usize> {
    let i = match handles.iter().position(Option::is_none) {
        Some(i) => i,
        None if handles.len() < MAX_HANDLES => {
            handles.push(None);
            handles.len() - 1
        }
        None => return None,
    };
    handles[i] = Some(open);
    Some(i)
}

fn handle_reply(id: u32, h: usize) -> Vec<u8> {
    let mut o = Out::new(HANDLE, id);
    o.bytes(&(h as u32).to_be_bytes());
    o.done()
}

fn request(kind: u8, id: u32, r: &mut Reader, handles: &mut Vec<Option<Open>>) -> Option<Vec<u8>> {
    Some(match kind {
        OPEN => {
            let path = r.text()?;
            let pflags = r.u32()?;
            let perm = r.attrs()?;
            use abi::fs::open as o;
            let api = [
                (P_WRITE | P_APPEND, o::WRITE),
                (P_CREAT, o::CREATE),
                (P_TRUNC, o::TRUNCATE),
                (P_APPEND, o::APPEND),
                (P_EXCL, o::EXCLUSIVE),
            ]
            .iter()
            .filter(|(p, _)| pflags & p != 0)
            .fold(0, |acc, (_, f)| acc | f);
            let _ = pflags & P_READ;
            let created = pflags & P_CREAT != 0 && fs::metadata(&path).is_err();
            match File::open_flags(&path, api) {
                Ok(f) => {
                    if created && let Some(p) = perm {
                        let _ = fs::chmod(&path, (p & 0o777) as u16);
                    }
                    match new_handle(handles, Open::File(f, 0)) {
                        Some(h) => handle_reply(id, h),
                        None => status(id, FAILURE),
                    }
                }
                Err(e) => status(id, code(e)),
            }
        }
        CLOSE => {
            let h = handle_of(r)?;
            match handles.get_mut(h).and_then(Option::take) {
                Some(_) => status(id, OK),
                None => status(id, FAILURE),
            }
        }
        READ => {
            let h = handle_of(r)?;
            let (offset, len) = (r.u64()?, r.u32()? as usize);
            let Some(Some(Open::File(f, pos))) = handles.get_mut(h) else {
                return Some(status(id, FAILURE));
            };
            let mut data = alloc::vec![0u8; len.min(MAX_READ)];
            let seek = if *pos == offset {
                Ok(())
            } else {
                f.seek(offset)
            };
            match seek.and_then(|()| f.read(&mut data)) {
                Ok(0) => status(id, EOF),
                Ok(n) => {
                    *pos = offset + n as u64;
                    let mut o = Out::new(DATA, id);
                    o.bytes(&data[..n]);
                    o.done()
                }
                Err(e) => status(id, code(e)),
            }
        }
        WRITE => {
            let h = handle_of(r)?;
            let offset = r.u64()?;
            let data = r.bytes()?;
            let Some(Some(Open::File(f, pos))) = handles.get_mut(h) else {
                return Some(status(id, FAILURE));
            };
            let seek = if *pos == offset {
                Ok(())
            } else {
                f.seek(offset)
            };
            match seek.and_then(|()| f.write_all(data)) {
                Ok(()) => {
                    *pos = offset + data.len() as u64;
                    status(id, OK)
                }
                Err(e) => status(id, code(e)),
            }
        }
        STAT | LSTAT => stat_reply(id, &r.text()?),
        FSTAT => {
            let h = handle_of(r)?;
            match handles.get(h) {
                Some(Some(Open::File(f, _))) => match f.metadata() {
                    Ok(m) => {
                        let mut o = Out::new(ATTRS, id);
                        o.attrs(m.size, m.uid, m.gid, m.perm, m.is_dir(), m.mtime);
                        o.done()
                    }
                    Err(e) => status(id, code(e)),
                },
                Some(Some(Open::Dir(p, _))) => stat_reply(id, &p.clone()),
                _ => status(id, FAILURE),
            }
        }
        SETSTAT => {
            let path = r.text()?;
            match r.attrs()? {
                Some(p) => match fs::chmod(&path, (p & 0o7777) as u16) {
                    Ok(()) => status(id, OK),
                    Err(e) => status(id, code(e)),
                },
                // Times and owners: not kept apart from the file's own (no API yet).
                None => status(id, OK),
            }
        }
        FSETSTAT => {
            let _ = handle_of(r)?;
            let _ = r.attrs()?;
            status(id, OK)
        }
        OPENDIR => {
            let path = normal(&r.text()?);
            match fs::metadata(&path) {
                Ok(m) if m.is_dir() => match fs::read_dir(&path) {
                    Ok(_) => match new_handle(handles, Open::Dir(path, false)) {
                        Some(h) => handle_reply(id, h),
                        None => status(id, FAILURE),
                    },
                    Err(e) => status(id, code(e)),
                },
                Ok(_) => status(id, FAILURE),
                Err(e) => status(id, code(e)),
            }
        }
        READDIR => {
            let h = handle_of(r)?;
            let Some(Some(Open::Dir(path, sent))) = handles.get_mut(h) else {
                return Some(status(id, FAILURE));
            };
            if *sent {
                return Some(status(id, EOF));
            }
            *sent = true;
            match fs::read_dir(path) {
                Ok(entries) => {
                    let mut o = Out::new(NAME, id);
                    o.u32(entries.len() as u32);
                    for e in &entries {
                        o.bytes(e.name.as_bytes());
                        o.bytes(long_name(&e.name, e).as_bytes());
                        o.attrs(e.size, e.uid, e.gid, e.perm, e.kind == Kind::Dir, e.mtime);
                    }
                    o.done()
                }
                Err(e) => status(id, code(e)),
            }
        }
        REMOVE => match fs::remove_file(&r.text()?) {
            Ok(()) => status(id, OK),
            Err(e) => status(id, code(e)),
        },
        MKDIR => {
            let path = r.text()?;
            let perm = r.attrs()?;
            match fs::create_dir(&path) {
                Ok(()) => {
                    if let Some(p) = perm {
                        let _ = fs::chmod(&path, (p & 0o777) as u16);
                    }
                    status(id, OK)
                }
                Err(e) => status(id, code(e)),
            }
        }
        RMDIR => match fs::remove_dir(&r.text()?) {
            Ok(()) => status(id, OK),
            Err(e) => status(id, code(e)),
        },
        REALPATH => {
            let path = normal(&r.text()?);
            let mut o = Out::new(NAME, id);
            o.u32(1);
            o.bytes(path.as_bytes());
            o.bytes(path.as_bytes());
            o.u32(0);
            o.done()
        }
        RENAME => {
            let (from, to) = (r.text()?, r.text()?);
            match fs::rename(&from, &to) {
                Ok(()) => status(id, OK),
                Err(e) => status(id, code(e)),
            }
        }
        _ => status(id, OP_UNSUPPORTED),
    })
}
