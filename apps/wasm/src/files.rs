//! WASI files (ADR-37): the directories a module was given (preopened at fds 3...)
//! and what it opens below them. Every path goes through `sandbox::join`, so none leads above
//! the directory it starts from; the module's descriptors are this table's only, so a made-up
//! one names nothing. `fs` checks the user's permissions on top, and has no symbolic links to
//! follow (`ext2::Kind::Other`).
//!
//! ADR-38: sockets. WASI Preview 1 has no call that opens one, so the import
//! module `seos` adds `listen` and `connect`, allowed by the module's `net` rules only; the
//! descriptor they give works with `sock_accept`, `sock_recv`, `sock_send`, `sock_shutdown`,
//! `fd_read`, `fd_write` and `fd_close`. `net`'s firewall applies as to any program.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use libos::fs::{File, Kind};
use libos::net::{Shutdown, TcpListener, TcpStream};
use wasmi::{Caller, Linker};

use crate::{EBADF, EFAULT, EINVAL, SUCCESS, WASI, Wasi, memory, refuel};

const EACCES: i32 = 2;
const EADDRINUSE: i32 = 3;
const ECONNREFUSED: i32 = 14;
const ECONNRESET: i32 = 15;
const ENOTCONN: i32 = 53;
const ENOTSOCK: i32 = 57;
const ETIMEDOUT: i32 = 73;
const EEXIST: i32 = 20;
const EIO: i32 = 29;
const EISDIR: i32 = 31;
const EMFILE: i32 = 33;
const ENOENT: i32 = 44;
const ENOMEM: i32 = 48;
const ENOSPC: i32 = 51;
const ENOSYS: i32 = 52;
const ENOTDIR: i32 = 54;
const ENOTEMPTY: i32 = 55;
const ENOTCAPABLE: i32 = 76;

/// `filetype` values.
const CHARACTER_DEVICE: u8 = 2;
const DIRECTORY: u8 = 3;
const REGULAR_FILE: u8 = 4;
const SOCKET_STREAM: u8 = 6;
/// `oflags`, `fdflags` and the rights bit for writing.
const O_CREAT: u32 = 1;
const O_DIRECTORY: u32 = 2;
const O_EXCL: u32 = 4;
const O_TRUNC: u32 = 8;
const FD_APPEND: u32 = 1;
const RIGHT_FD_WRITE: u64 = 1 << 6;
/// Open descriptors a module may hold.
const MAX_FDS: usize = 64;

/// The WASI calls this file defines.
pub const NAMES: &[&str] = &[
    "fd_write",
    "fd_read",
    "fd_seek",
    "fd_close",
    "fd_prestat_get",
    "fd_prestat_dir_name",
    "fd_fdstat_get",
    "fd_filestat_get",
    "fd_readdir",
    "path_open",
    "path_filestat_get",
    "path_create_directory",
    "path_remove_directory",
    "path_unlink_file",
    "poll_oneoff",
    "sock_accept",
    "sock_recv",
    "sock_send",
    "sock_shutdown",
];
/// seOS's own import module (`examples/wasm/src/lib.rs`).
pub const SEOS: &str = "seos";

enum Entry {
    /// A directory: the given one it lies in (index in `roots`) and its components below it.
    Dir {
        root: usize,
        rel: Vec<String>,
    },
    File {
        file: File,
        pos: u64,
    },
    Listener(TcpListener),
    Stream(TcpStream),
}

pub struct Files {
    /// Each given directory: its path in the system, and the path the module sees.
    roots: Vec<(String, String)>,
    /// Indexed by descriptor; 0-2 are stdin, stdout and stderr (not here).
    fds: Vec<Option<Entry>>,
    /// What the module was given; its `net` rules decide `listen` and `connect`.
    grants: sandbox::Grants,
}

impl Files {
    pub fn new(mut grants: sandbox::Grants) -> Files {
        let roots = core::mem::take(&mut grants.dirs);
        let mut fds: Vec<Option<Entry>> = vec![None, None, None];
        for root in 0..roots.len() {
            fds.push(Some(Entry::Dir {
                root,
                rel: Vec::new(),
            }));
        }
        Files { roots, fds, grants }
    }

    fn host(&self, root: usize, rel: &[String]) -> String {
        let base = self.roots[root].0.trim_end_matches('/');
        match (base.is_empty(), rel.is_empty()) {
            (true, true) => String::from("/"),
            (false, true) => String::from(base),
            _ => format!("{base}/{}", rel.join("/")),
        }
    }

    fn get(&mut self, fd: u32) -> Option<&mut Entry> {
        self.fds.get_mut(fd as usize)?.as_mut()
    }

    fn add(&mut self, e: Entry) -> Result<u32, i32> {
        if let Some(i) = self.fds.iter().skip(3).position(Option::is_none) {
            self.fds[i + 3] = Some(e);
            return Ok(i as u32 + 3);
        }
        if self.fds.len() >= MAX_FDS {
            return Err(EMFILE);
        }
        self.fds.push(Some(e));
        Ok(self.fds.len() as u32 - 1)
    }

    /// `path` below directory `dirfd`: the given directory it is in, its components, and its
    /// path in the system.
    fn resolve(&mut self, dirfd: u32, path: &str) -> Result<(usize, Vec<String>, String), i32> {
        let (root, rel) = match self.get(dirfd) {
            Some(Entry::Dir { root, rel }) => (*root, rel.clone()),
            Some(_) => return Err(ENOTDIR),
            None => return Err(EBADF),
        };
        let rel = sandbox::join(&rel, path).map_err(|_| ENOTCAPABLE)?;
        let host = self.host(root, &rel);
        Ok((root, rel, host))
    }
}

fn errno(e: libos::Error) -> i32 {
    use libos::Error::*;
    match e {
        NotFound => ENOENT,
        NotPermitted => EACCES,
        Exists => EEXIST,
        NotDir => ENOTDIR,
        IsDir => EISDIR,
        NotEmpty => ENOTEMPTY,
        NoSpace => ENOSPC,
        NoMemory => ENOMEM,
        BadHandle => EBADF,
        Refused => ECONNREFUSED,
        TimedOut => ETIMEDOUT,
        Closed => ECONNRESET,
        _ => EIO,
    }
}

fn put(c: &mut Caller<'_, Wasi>, at: u32, data: &[u8]) -> bool {
    memory(c).is_some_and(|m| m.write(c, at as usize, data).is_ok())
}

fn get_bytes(c: &Caller<'_, Wasi>, at: u32, len: u32) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    memory(c)?.read(c, at as usize, &mut buf).ok()?;
    Some(buf)
}

fn get_str(c: &Caller<'_, Wasi>, at: u32, len: u32) -> Result<String, i32> {
    let bytes = get_bytes(c, at, len).ok_or(EFAULT)?;
    String::from_utf8(bytes).map_err(|_| EINVAL)
}

fn get_u32(c: &Caller<'_, Wasi>, at: u32) -> Option<u32> {
    Some(u32::from_le_bytes(get_bytes(c, at, 4)?.try_into().ok()?))
}

/// The (address, length) pairs of an iovec list.
fn iovecs(c: &Caller<'_, Wasi>, at: u32, n: u32) -> Option<Vec<(u32, u32)>> {
    (0..n)
        .map(|i| Some((get_u32(c, at + i * 8)?, get_u32(c, at + i * 8 + 4)?)))
        .collect()
}

/// A `filestat` (64 bytes): type, size, times (ns); no device or inode numbers.
fn filestat(filetype: u8, size: u64, mtime_s: u64) -> [u8; 64] {
    let mut b = [0u8; 64];
    b[16] = filetype;
    b[24..32].copy_from_slice(&1u64.to_le_bytes());
    b[32..40].copy_from_slice(&size.to_le_bytes());
    let ns = (mtime_s * 1_000_000_000).to_le_bytes();
    for at in [40, 48, 56] {
        b[at..at + 8].copy_from_slice(&ns);
    }
    b
}

fn file_type(kind: Kind) -> u8 {
    match kind {
        Kind::Dir => DIRECTORY,
        Kind::File => REGULAR_FILE,
        Kind::Other => 0,
    }
}

fn stat_of(meta: &libos::fs::Metadata) -> [u8; 64] {
    filestat(file_type(meta.kind), meta.size, meta.mtime)
}

pub fn define(l: &mut Linker<Wasi>) -> Result<(), wasmi::errors::LinkerError> {
    l.func_wrap(
        WASI,
        "fd_prestat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, out: u32| {
            let i = fd.wrapping_sub(3) as usize;
            let Some((_, name)) = c.data().files.roots.get(i) else {
                return EBADF;
            };
            let mut b = [0u8; 8];
            b[4..].copy_from_slice(&(name.len() as u32).to_le_bytes());
            if put(&mut c, out, &b) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_prestat_dir_name",
        |mut c: Caller<'_, Wasi>, fd: u32, at: u32, len: u32| {
            let i = fd.wrapping_sub(3) as usize;
            let Some((_, name)) = c.data().files.roots.get(i).cloned() else {
                return EBADF;
            };
            let n = name.len().min(len as usize);
            if put(&mut c, at, &name.as_bytes()[..n]) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_fdstat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, out: u32| {
            let filetype = match fd {
                0..=2 => CHARACTER_DEVICE,
                _ => match c.data_mut().files.get(fd) {
                    Some(Entry::Dir { .. }) => DIRECTORY,
                    Some(Entry::File { .. }) => REGULAR_FILE,
                    Some(_) => SOCKET_STREAM,
                    None => return EBADF,
                },
            };
            // Every right: what a descriptor may do is decided here and by `fs`, not by rights.
            let mut b = [0u8; 24];
            b[0] = filetype;
            b[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
            b[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
            if put(&mut c, out, &b) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_filestat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, out: u32| {
            let stat = match fd {
                0..=2 => filestat(CHARACTER_DEVICE, 0, 0),
                _ => {
                    let files = &mut c.data_mut().files;
                    let host = match files.get(fd) {
                        Some(Entry::File { file, .. }) => match file.metadata() {
                            Ok(m) => Ok(stat_of(&m)),
                            Err(e) => Err(errno(e)),
                        },
                        Some(Entry::Dir { root, rel }) => {
                            let (root, rel) = (*root, rel.clone());
                            let host = files.host(root, &rel);
                            libos::fs::metadata(&host)
                                .map(|m| stat_of(&m))
                                .map_err(errno)
                        }
                        Some(_) => Ok(filestat(SOCKET_STREAM, 0, 0)),
                        None => Err(EBADF),
                    };
                    match host {
                        Ok(s) => s,
                        Err(e) => return e,
                    }
                }
            };
            if put(&mut c, out, &stat) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "path_filestat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, _flags: u32, at: u32, len: u32, out: u32| {
            let path = match get_str(&c, at, len) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let host = match c.data_mut().files.resolve(fd, &path) {
                Ok((_, _, h)) => h,
                Err(e) => return e,
            };
            match libos::fs::metadata(&host) {
                Ok(m) => {
                    if put(&mut c, out, &stat_of(&m)) {
                        SUCCESS
                    } else {
                        EFAULT
                    }
                }
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "path_open",
        |mut c: Caller<'_, Wasi>,
         dirfd: u32,
         _dirflags: u32,
         at: u32,
         len: u32,
         oflags: u32,
         rights: u64,
         _inheriting: u64,
         fdflags: u32,
         out: u32| {
            let path = match get_str(&c, at, len) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let files = &mut c.data_mut().files;
            let (root, rel, host) = match files.resolve(dirfd, &path) {
                Ok(r) => r,
                Err(e) => return e,
            };
            let is_dir = libos::fs::metadata(&host).is_ok_and(|m| m.is_dir());
            let entry = if oflags & O_DIRECTORY != 0 || (is_dir && oflags & O_CREAT == 0) {
                if !is_dir {
                    return if libos::fs::metadata(&host).is_ok() {
                        ENOTDIR
                    } else {
                        ENOENT
                    };
                }
                Entry::Dir { root, rel }
            } else {
                use abi::fs::open;
                let mut flags = 0;
                if rights & RIGHT_FD_WRITE != 0 || oflags & (O_CREAT | O_TRUNC) != 0 {
                    flags |= open::WRITE;
                }
                if oflags & O_CREAT != 0 {
                    flags |= open::CREATE;
                }
                if oflags & O_TRUNC != 0 {
                    flags |= open::TRUNCATE;
                }
                if oflags & O_EXCL != 0 {
                    flags |= open::EXCLUSIVE;
                }
                if fdflags & FD_APPEND != 0 {
                    flags |= open::WRITE | open::APPEND;
                }
                match File::open_flags(&host, flags) {
                    Ok(file) => Entry::File { file, pos: 0 },
                    Err(e) => return errno(e),
                }
            };
            match files.add(entry) {
                Ok(fd) => {
                    if put(&mut c, out, &fd.to_le_bytes()) {
                        SUCCESS
                    } else {
                        EFAULT
                    }
                }
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_read",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, out: u32| {
            refuel(&mut c);
            let Some(list) = iovecs(&c, iovs, n) else {
                return EFAULT;
            };
            let mut total = 0u32;
            for (at, len) in list {
                let mut buf = vec![0u8; len as usize];
                let got = if fd == 0 {
                    libos::read_stdin(&mut buf)
                } else {
                    match c.data_mut().files.get(fd) {
                        Some(Entry::File { file, pos }) => file.read(&mut buf).inspect(|&k| {
                            *pos += k as u64;
                        }),
                        Some(Entry::Stream(s)) => s.read(&mut buf),
                        Some(Entry::Dir { .. }) => return EISDIR,
                        Some(Entry::Listener(_)) => return ENOTCONN,
                        None => return EBADF,
                    }
                };
                let got = match got {
                    Ok(k) => k,
                    Err(e) => return errno(e),
                };
                if !put(&mut c, at, &buf[..got]) {
                    return EFAULT;
                }
                total += got as u32;
                // A short read: what is there for now (stdin and sockets read once, as
                // waiting for more could wait for ever).
                if got < len as usize || fd == 0 || got == 0 {
                    break;
                }
            }
            if put(&mut c, out, &total.to_le_bytes()) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_write",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, out: u32| {
            refuel(&mut c);
            let Some(list) = iovecs(&c, iovs, n) else {
                return EFAULT;
            };
            let mut total = 0u32;
            for (at, len) in list {
                let Some(data) = get_bytes(&c, at, len) else {
                    return EFAULT;
                };
                let done = match fd {
                    1 | 2 => libos::stdio::write_fd(fd as usize, &data),
                    _ => match c.data_mut().files.get(fd) {
                        Some(Entry::File { file, pos }) => file.write_all(&data).inspect(|()| {
                            *pos += data.len() as u64;
                        }),
                        Some(Entry::Stream(s)) => s.write_all(&data),
                        Some(Entry::Dir { .. }) => return EISDIR,
                        Some(Entry::Listener(_)) => return ENOTCONN,
                        None => return EBADF,
                    },
                };
                if let Err(e) = done {
                    return errno(e);
                }
                total += len;
            }
            if put(&mut c, out, &total.to_le_bytes()) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_seek",
        |mut c: Caller<'_, Wasi>, fd: u32, offset: i64, whence: u32, out: u32| {
            let (file, pos) = match c.data_mut().files.get(fd) {
                Some(Entry::File { file, pos }) => (file, pos),
                None if fd > 2 => return EBADF,
                _ => return ESPIPE,
            };
            let base = match whence {
                0 => 0,
                1 => *pos as i64,
                2 => match file.metadata() {
                    Ok(m) => m.size as i64,
                    Err(e) => return errno(e),
                },
                _ => return EINVAL,
            };
            let Some(new) = base.checked_add(offset).filter(|&n| n >= 0) else {
                return EINVAL;
            };
            if let Err(e) = file.seek(new as u64) {
                return errno(e);
            }
            *pos = new as u64;
            if put(&mut c, out, &(new as u64).to_le_bytes()) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(WASI, "fd_close", |mut c: Caller<'_, Wasi>, fd: u32| {
        if fd <= 2 {
            return SUCCESS;
        }
        match c.data_mut().files.fds.get_mut(fd as usize) {
            Some(slot @ Some(_)) => {
                *slot = None;
                SUCCESS
            }
            _ => EBADF,
        }
    })?;
    l.func_wrap(
        WASI,
        "fd_readdir",
        |mut c: Caller<'_, Wasi>, fd: u32, buf: u32, len: u32, cookie: u64, out: u32| {
            refuel(&mut c);
            let files = &mut c.data_mut().files;
            let host = match files.get(fd) {
                Some(Entry::Dir { root, rel }) => {
                    let (root, rel) = (*root, rel.clone());
                    files.host(root, &rel)
                }
                Some(_) => return ENOTDIR,
                None => return EBADF,
            };
            let entries = match libos::fs::read_dir(&host) {
                Ok(e) => e,
                Err(e) => return errno(e),
            };
            // Dirents (24 bytes, then the name) from entry `cookie` on, as many as fit; the
            // last may be cut, as WASI allows.
            let mut bytes = Vec::new();
            for (i, e) in entries.iter().enumerate().skip(cookie as usize) {
                if bytes.len() >= len as usize {
                    break;
                }
                let mut d = [0u8; 24];
                d[0..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
                d[8..16].copy_from_slice(&(i as u64 + 1).to_le_bytes());
                d[16..20].copy_from_slice(&(e.name.len() as u32).to_le_bytes());
                d[20] = file_type(e.kind);
                bytes.extend_from_slice(&d);
                bytes.extend_from_slice(e.name.as_bytes());
            }
            bytes.truncate(len as usize);
            if put(&mut c, buf, &bytes) && put(&mut c, out, &(bytes.len() as u32).to_le_bytes()) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    for (name, op) in [
        ("path_create_directory", 0u8),
        ("path_remove_directory", 1),
        ("path_unlink_file", 2),
    ] {
        l.func_wrap(
            WASI,
            name,
            move |mut c: Caller<'_, Wasi>, fd: u32, at: u32, len: u32| {
                let path = match get_str(&c, at, len) {
                    Ok(p) => p,
                    Err(e) => return e,
                };
                let host = match c.data_mut().files.resolve(fd, &path) {
                    Ok((_, rel, h)) if !rel.is_empty() => h,
                    // The given directory itself is not the module's to remove.
                    Ok(_) => return ENOTCAPABLE,
                    Err(e) => return e,
                };
                let done = match op {
                    0 => libos::fs::create_dir(&host),
                    1 => libos::fs::remove_dir(&host),
                    _ => libos::fs::remove_file(&host),
                };
                done.map_or_else(errno, |()| SUCCESS)
            },
        )?;
    }
    // Sleeping: clock subscriptions only (`std::thread::sleep`); waiting on descriptors is
    // not offered yet (sockets).
    l.func_wrap(
        WASI,
        "poll_oneoff",
        |mut c: Caller<'_, Wasi>, subs: u32, events: u32, n: u32, out: u32| {
            refuel(&mut c);
            if n == 0 {
                return EINVAL;
            }
            let mut first: Option<(u64, u64)> = None; // (userdata, ns to wait)
            for i in 0..n {
                let Some(s) = get_bytes(&c, subs + i * 48, 48) else {
                    return EFAULT;
                };
                if s[8] != 0 {
                    return ENOSYS;
                }
                let word = |at: usize| u64::from_le_bytes(s[at..at + 8].try_into().unwrap());
                let (userdata, timeout, abstime) = (word(0), word(24), s[40] & 1 != 0);
                let now = libos::now().as_nanos() as u64;
                let wait = if abstime {
                    timeout.saturating_sub(now)
                } else {
                    timeout
                };
                if first.is_none_or(|(_, w)| wait < w) {
                    first = Some((userdata, wait));
                }
            }
            let (userdata, wait) = first.unwrap_or((0, 0));
            let _ = libos::sleep(core::time::Duration::from_nanos(wait));
            let mut e = [0u8; 32];
            e[0..8].copy_from_slice(&userdata.to_le_bytes());
            if put(&mut c, events, &e) && put(&mut c, out, &1u32.to_le_bytes()) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    define_sockets(l)
}

const ESPIPE: i32 = 70;

/// Gives `entry` a descriptor and writes it at `out`.
fn give(c: &mut Caller<'_, Wasi>, entry: Entry, out: u32) -> i32 {
    match c.data_mut().files.add(entry) {
        Ok(fd) if put(c, out, &fd.to_le_bytes()) => SUCCESS,
        Ok(_) => EFAULT,
        Err(e) => e,
    }
}

fn define_sockets(l: &mut Linker<Wasi>) -> Result<(), wasmi::errors::LinkerError> {
    l.func_wrap(
        SEOS,
        "listen",
        |mut c: Caller<'_, Wasi>, port: u32, out: u32| {
            refuel(&mut c);
            let Ok(port) = u16::try_from(port).map_err(drop).and_then(|p| match p {
                0 => Err(()),
                p => Ok(p),
            }) else {
                return EINVAL;
            };
            if !c.data().files.grants.may_listen(port) {
                return EACCES;
            }
            match TcpListener::bind(port) {
                Ok(l) => give(&mut c, Entry::Listener(l), out),
                Err(libos::Error::Exists) => EADDRINUSE,
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        SEOS,
        "connect",
        |mut c: Caller<'_, Wasi>, at: u32, len: u32, port: u32, out: u32| {
            refuel(&mut c);
            let host = match get_str(&c, at, len) {
                Ok(h) => h,
                Err(e) => return e,
            };
            let Ok(port) = u16::try_from(port) else {
                return EINVAL;
            };
            if port == 0 || host.is_empty() {
                return EINVAL;
            }
            if !c.data().files.grants.may_connect(&host, port) {
                return EACCES;
            }
            match TcpStream::connect_host(&host, port, None) {
                Ok(s) => give(&mut c, Entry::Stream(s), out),
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "sock_accept",
        |mut c: Caller<'_, Wasi>, fd: u32, _flags: u32, out: u32| {
            refuel(&mut c);
            let got = match c.data_mut().files.get(fd) {
                Some(Entry::Listener(l)) => l.accept(),
                Some(_) => return ENOTSOCK,
                None => return EBADF,
            };
            match got {
                Ok((s, _)) => give(&mut c, Entry::Stream(s), out),
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "sock_recv",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, flags: u32, out: u32, oflags: u32| {
            refuel(&mut c);
            // RECV_PEEK and RECV_WAITALL are not offered.
            if flags != 0 {
                return ENOSYS;
            }
            let Some(&(at, len)) = iovecs(&c, iovs, n).as_deref().and_then(|l| l.first()) else {
                return if n == 0 { EINVAL } else { EFAULT };
            };
            let mut buf = vec![0u8; len as usize];
            let got = match c.data_mut().files.get(fd) {
                Some(Entry::Stream(s)) => s.read(&mut buf),
                Some(Entry::Listener(_)) => return ENOTCONN,
                Some(_) => return ENOTSOCK,
                None => return EBADF,
            };
            match got {
                Ok(k)
                    if put(&mut c, at, &buf[..k])
                        && put(&mut c, out, &(k as u32).to_le_bytes())
                        && put(&mut c, oflags, &0u16.to_le_bytes()) =>
                {
                    SUCCESS
                }
                Ok(_) => EFAULT,
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "sock_send",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, _flags: u32, out: u32| {
            refuel(&mut c);
            let Some(list) = iovecs(&c, iovs, n) else {
                return EFAULT;
            };
            let mut total = 0u32;
            for (at, len) in list {
                let Some(data) = get_bytes(&c, at, len) else {
                    return EFAULT;
                };
                let sent = match c.data_mut().files.get(fd) {
                    Some(Entry::Stream(s)) => s.write_all(&data),
                    Some(Entry::Listener(_)) => return ENOTCONN,
                    Some(_) => return ENOTSOCK,
                    None => return EBADF,
                };
                if let Err(e) = sent {
                    return errno(e);
                }
                total += len;
            }
            if put(&mut c, out, &total.to_le_bytes()) {
                SUCCESS
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "sock_shutdown",
        |mut c: Caller<'_, Wasi>, fd: u32, how: u32| {
            let how = match how {
                1 => Shutdown::Read,
                2 => Shutdown::Write,
                3 => Shutdown::Both,
                _ => return EINVAL,
            };
            match c.data_mut().files.get(fd) {
                Some(Entry::Stream(s)) => s.shutdown(how).map_or_else(errno, |()| SUCCESS),
                Some(Entry::Listener(_)) => ENOTCONN,
                Some(_) => ENOTSOCK,
                None => EBADF,
            }
        },
    )?;
    Ok(())
}
