//! WASI files (ADR-37): the directories a module was given (preopened at fds 3...)
//! and what it opens below them. Every path goes through `sandbox::join`, or `sandbox::follow`
//! where it holds `..` or symbolic links, so none leads above the directory descriptor it
//! starts from; the module's descriptors are this table's only, so a made-up one names
//! nothing. `fs` checks the user's permissions on top, and follows no symbolic link (ADR-41).
//!
//! ADR-38: sockets. WASI Preview 1 has no call that opens one, so the import
//! module `seos` adds `listen` and `connect`, allowed by the module's `net` rules only; the
//! descriptor they give works with `sock_accept`, `sock_recv`, `sock_send`, `sock_shutdown`,
//! `fd_read`, `fd_write` and `fd_close`. `net`'s firewall applies as to any program.
//!
//! ADR-40: all of WASI Preview 1, checked by the official `wasi-testsuite`.
//! stdin, stdout and stderr are descriptors like the others (closed, renumbered); each
//! descriptor keeps its flags (`APPEND`, `NONBLOCK`, `SYNC`) and what it was opened for
//! (reading, writing), from which its rights are reported.
//!
//! ADR-41: symbolic and hard links. `fs` keeps them and follows none; links are followed here,
//! one name at a time, inside the directory descriptor a path starts from (`sandbox::follow`):
//! a target is taken from its link's directory, may not lead above that descriptor, and may not
//! be absolute (`ENOTCAPABLE`); more than 40 on one path is `ELOOP`.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::engine::{Caller, Linker};
use libos::fs::{File, Kind};
use libos::net::{Shutdown, TcpListener, TcpStream};
use libos::{PollFd, Source};

use crate::wasi::{EBADF, EFAULT, EINVAL, SUCCESS, WASI, Wasi, memory, refuel};

pub(crate) const EACCES: i32 = 2;
pub(crate) const EADDRINUSE: i32 = 3;
pub(crate) const EAGAIN: i32 = 6;
pub(crate) const ECONNREFUSED: i32 = 14;
pub(crate) const ECONNRESET: i32 = 15;
pub(crate) const EEXIST: i32 = 20;
pub(crate) const EFBIG: i32 = 22;
pub(crate) const EIO: i32 = 29;
pub(crate) const EISDIR: i32 = 31;
pub(crate) const EMFILE: i32 = 33;
pub(crate) const ENAMETOOLONG: i32 = 37;
pub(crate) const ENOENT: i32 = 44;
pub(crate) const ENOMEM: i32 = 48;
pub(crate) const ENOSPC: i32 = 51;
pub(crate) const ENOTCONN: i32 = 53;
pub(crate) const ENOTDIR: i32 = 54;
pub(crate) const ENOTEMPTY: i32 = 55;
pub(crate) const ENOTSOCK: i32 = 57;
pub(crate) const ENOTSUP: i32 = 58;
pub(crate) const ESPIPE: i32 = 70;
pub(crate) const ETIMEDOUT: i32 = 73;
pub(crate) const ENOTCAPABLE: i32 = 76;
pub(crate) const ELOOP: i32 = 32;

/// `filetype` values.
const UNKNOWN: u8 = 0;
const CHARACTER_DEVICE: u8 = 2;
const DIRECTORY: u8 = 3;
const REGULAR_FILE: u8 = 4;
const SOCKET_STREAM: u8 = 6;
const SYMBOLIC_LINK: u8 = 7;
/// `lookupflags`: follow a symbolic link that is the path's last name.
const LOOKUP_FOLLOW: u32 = 1;
/// `oflags`.
pub(crate) const O_CREAT: u32 = 1;
pub(crate) const O_DIRECTORY: u32 = 2;
pub(crate) const O_EXCL: u32 = 4;
pub(crate) const O_TRUNC: u32 = 8;
/// `fdflags`.
const FD_APPEND: u16 = 1;
pub(crate) const FD_DSYNC: u16 = 2;
const FD_NONBLOCK: u16 = 4;
pub(crate) const FD_RSYNC: u16 = 8;
pub(crate) const FD_SYNC: u16 = 16;
const FD_ALL: u16 = 31;
/// `fstflags`.
const ATIM: u32 = 1;
const ATIM_NOW: u32 = 2;
const MTIM: u32 = 4;
const MTIM_NOW: u32 = 8;
/// `riflags`, `roflags`.
const RECV_PEEK: u32 = 1;
const RECV_WAITALL: u32 = 2;
/// Event types of `poll_oneoff`.
const EVENT_CLOCK: u8 = 0;
const EVENT_FD_READ: u8 = 1;
const EVENT_FD_WRITE: u8 = 2;
const EVENT_HANGUP: u16 = 1;

/// Rights, by bit.
mod right {
    pub const FD_DATASYNC: u64 = 1 << 0;
    pub const FD_READ: u64 = 1 << 1;
    pub const FD_SEEK: u64 = 1 << 2;
    pub const FD_FDSTAT_SET_FLAGS: u64 = 1 << 3;
    pub const FD_SYNC: u64 = 1 << 4;
    pub const FD_TELL: u64 = 1 << 5;
    pub const FD_WRITE: u64 = 1 << 6;
    pub const FD_ADVISE: u64 = 1 << 7;
    pub const FD_ALLOCATE: u64 = 1 << 8;
    /// `path_create_directory` (9) to `path_filestat_get` (18), `fd_readdir` (14) among them.
    pub const PATH_9_TO_18: u64 = 0x7fe00;
    pub const PATH_FILESTAT_SET_TIMES: u64 = 1 << 20;
    pub const FD_FILESTAT_GET: u64 = 1 << 21;
    pub const FD_FILESTAT_SET_SIZE: u64 = 1 << 22;
    pub const FD_FILESTAT_SET_TIMES: u64 = 1 << 23;
    pub const PATH_SYMLINK: u64 = 1 << 24;
    pub const PATH_REMOVE_DIRECTORY: u64 = 1 << 25;
    pub const PATH_UNLINK_FILE: u64 = 1 << 26;
    pub const POLL_FD_READWRITE: u64 = 1 << 27;
    pub const SOCK_SHUTDOWN: u64 = 1 << 28;
    pub const SOCK_ACCEPT: u64 = 1 << 29;

    pub const FILE: u64 = FD_DATASYNC
        | FD_READ
        | FD_SEEK
        | FD_FDSTAT_SET_FLAGS
        | FD_SYNC
        | FD_TELL
        | FD_WRITE
        | FD_ADVISE
        | FD_ALLOCATE
        | FD_FILESTAT_GET
        | FD_FILESTAT_SET_SIZE
        | FD_FILESTAT_SET_TIMES
        | POLL_FD_READWRITE;
    /// Not `path_filestat_set_size` (no call uses it in Preview 1) nor seeking.
    pub const DIR: u64 = FD_DATASYNC
        | FD_FDSTAT_SET_FLAGS
        | FD_SYNC
        | PATH_9_TO_18
        | PATH_FILESTAT_SET_TIMES
        | FD_FILESTAT_GET
        | FD_FILESTAT_SET_TIMES
        | PATH_SYMLINK
        | PATH_REMOVE_DIRECTORY
        | PATH_UNLINK_FILE
        | POLL_FD_READWRITE;
    /// No seek or tell: what wasi-libc's `isatty` looks for.
    pub const STDIO: u64 =
        FD_READ | FD_WRITE | FD_FDSTAT_SET_FLAGS | FD_FILESTAT_GET | POLL_FD_READWRITE;
    pub const SOCKET: u64 = FD_READ
        | FD_WRITE
        | FD_FDSTAT_SET_FLAGS
        | FD_FILESTAT_GET
        | POLL_FD_READWRITE
        | SOCK_SHUTDOWN
        | SOCK_ACCEPT;
}

/// Open descriptors a module may hold.
const MAX_FDS: usize = 64;

/// The WASI calls this file defines.
pub const NAMES: &[&str] = &[
    "fd_advise",
    "fd_allocate",
    "fd_close",
    "fd_datasync",
    "fd_fdstat_get",
    "fd_fdstat_set_flags",
    "fd_fdstat_set_rights",
    "fd_filestat_get",
    "fd_filestat_set_size",
    "fd_filestat_set_times",
    "fd_pread",
    "fd_prestat_get",
    "fd_prestat_dir_name",
    "fd_pwrite",
    "fd_read",
    "fd_readdir",
    "fd_renumber",
    "fd_seek",
    "fd_sync",
    "fd_tell",
    "fd_write",
    "path_create_directory",
    "path_filestat_get",
    "path_filestat_set_times",
    "path_link",
    "path_open",
    "path_readlink",
    "path_remove_directory",
    "path_rename",
    "path_symlink",
    "path_unlink_file",
    "poll_oneoff",
    "sock_accept",
    "sock_recv",
    "sock_send",
    "sock_shutdown",
];
/// seOS's own import module (`examples/wasm/src/lib.rs`).
pub const SEOS: &str = "seos";

pub(crate) enum Entry {
    /// stdin (0), stdout (1) or stderr (2), wherever the descriptor now is.
    Stdio(usize),
    /// A directory: the given one it lies in (index in `roots`) and its components below it;
    /// `preopen` while it is a given directory's own descriptor (`fd_prestat_get`).
    Dir {
        root: usize,
        rel: Vec<String>,
        preopen: bool,
    },
    File {
        file: File,
        pos: u64,
        read: bool,
        write: bool,
    },
    Listener(TcpListener),
    Stream(TcpStream),
}

pub(crate) struct Desc {
    pub(crate) entry: Entry,
    /// WASI `fdflags`.
    pub(crate) flags: u16,
}

pub struct Files {
    /// Each given directory: its path in the system, and the path the module sees.
    pub(crate) roots: Vec<(String, String)>,
    /// Indexed by descriptor.
    pub(crate) fds: Vec<Option<Desc>>,
    /// What the module was given; its `net` rules decide `listen` and `connect`.
    pub(crate) grants: sandbox::Grants,
}

/// A path below a directory descriptor: the given directory it is in, its components, its
/// path in the system, and whether it ended with `/` (then it must be a directory).
pub(crate) struct Resolved {
    pub(crate) root: usize,
    pub(crate) rel: Vec<String>,
    pub(crate) host: String,
    pub(crate) slash: bool,
}

impl Files {
    pub fn new(mut grants: sandbox::Grants) -> Files {
        let roots = core::mem::take(&mut grants.dirs);
        let desc = |entry| Some(Desc { entry, flags: 0 });
        let mut fds: Vec<Option<Desc>> = (0..3).map(|n| desc(Entry::Stdio(n))).collect();
        for root in 0..roots.len() {
            fds.push(desc(Entry::Dir {
                root,
                rel: Vec::new(),
                preopen: true,
            }));
        }
        Files { roots, fds, grants }
    }

    pub(crate) fn host(&self, root: usize, rel: &[String]) -> String {
        let base = self.roots[root].0.trim_end_matches('/');
        match (base.is_empty(), rel.is_empty()) {
            (true, true) => String::from("/"),
            (false, true) => String::from(base),
            _ => format!("{base}/{}", rel.join("/")),
        }
    }

    pub(crate) fn desc(&mut self, fd: u32) -> Option<&mut Desc> {
        self.fds.get_mut(fd as usize)?.as_mut()
    }

    pub(crate) fn get(&mut self, fd: u32) -> Option<&mut Entry> {
        self.desc(fd).map(|d| &mut d.entry)
    }

    pub(crate) fn add(&mut self, entry: Entry, flags: u16) -> Result<u32, i32> {
        let desc = Some(Desc { entry, flags });
        if let Some(i) = self.fds.iter().position(Option::is_none) {
            self.fds[i] = desc;
            return Ok(i as u32);
        }
        if self.fds.len() >= MAX_FDS {
            return Err(EMFILE);
        }
        self.fds.push(desc);
        Ok(self.fds.len() as u32 - 1)
    }

    /// `path` below directory `dirfd`. `..` may not lead above `dirfd` itself (as cap-std):
    /// a directory descriptor is a capability for what is below it only. Symbolic links on the
    /// way are followed inside it (ADR-41), the last name only with `follow`.
    pub(crate) fn resolve(
        &mut self,
        dirfd: u32,
        path: &str,
        follow: bool,
    ) -> Result<Resolved, i32> {
        let (root, base) = match self.get(dirfd) {
            Some(Entry::Dir { root, rel, .. }) => (*root, rel.clone()),
            Some(_) => return Err(ENOTDIR),
            None => return Err(EBADF),
        };
        if path.contains('\0') {
            return Err(EINVAL);
        }
        if path.is_empty() {
            return Err(ENOENT);
        }
        // Most paths hold no link and no `..`: one look at the last name tells (`fs` answers
        // `Loop` for a link on the way). Otherwise, one name at a time.
        let mut rel = base.clone();
        rel.extend(sandbox::join(&[], path).map_err(|_| ENOTCAPABLE)?);
        let plain = !path.split('/').any(|p| p == "..")
            && match libos::fs::metadata(&self.host(root, &rel)) {
                Err(libos::Error::Loop) => false,
                Ok(m) => !(follow && m.kind == Kind::Symlink),
                Err(_) => true,
            };
        if !plain {
            let this = &*self;
            rel = sandbox::follow(&base, path, follow, |parts| {
                let host = this.host(root, parts);
                match libos::fs::metadata(&host) {
                    Ok(m) if m.kind == Kind::Symlink => libos::fs::read_link(&host).map(Some),
                    // Not there, or not a directory: the call itself says so.
                    Ok(_) | Err(libos::Error::NotFound | libos::Error::NotDir) => Ok(None),
                    Err(e) => Err(e),
                }
            })
            .map_err(|e| match e {
                sandbox::Follow::Denied => ENOTCAPABLE,
                sandbox::Follow::Loop => ELOOP,
                sandbox::Follow::Io(e) => errno(e),
            })?;
        }
        let host = self.host(root, &rel);
        let slash = path.ends_with('/');
        Ok(Resolved {
            root,
            rel,
            host,
            slash,
        })
    }
}

pub(crate) fn errno(e: libos::Error) -> i32 {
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
        WouldBlock => EAGAIN,
        TooLarge => ENAMETOOLONG,
        BadRequest => EINVAL,
        Loop => ELOOP,
        _ => EIO,
    }
}

fn put(c: &mut Caller<'_, Wasi>, at: u32, data: &[u8]) -> bool {
    memory(c).is_some_and(|m| m.write(c, at as usize, data).is_ok())
}

/// `SUCCESS` once `data` is at `at`.
fn reply(c: &mut Caller<'_, Wasi>, at: u32, data: &[u8]) -> i32 {
    if put(c, at, data) { SUCCESS } else { EFAULT }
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

/// `path` below `fd`, read from the module's memory; a symbolic link as its last name is
/// followed with `follow`.
fn path_at(
    c: &mut Caller<'_, Wasi>,
    fd: u32,
    at: u32,
    len: u32,
    follow: bool,
) -> Result<Resolved, i32> {
    let path = get_str(c, at, len)?;
    c.data_mut().files.resolve(fd, &path, follow)
}

/// A `filestat` (64 bytes): device, inode, type, links, size, times (ns).
fn filestat(filetype: u8, meta: Option<&libos::fs::Metadata>) -> [u8; 64] {
    let mut b = [0u8; 64];
    b[16] = filetype;
    let links = meta.map_or(1, |m| m.links.max(1) as u64);
    b[24..32].copy_from_slice(&links.to_le_bytes());
    if let Some(m) = meta {
        let ns = |s: u64, n: u32| s.saturating_mul(1_000_000_000).saturating_add(n as u64);
        b[0..8].copy_from_slice(&(m.dev as u64).to_le_bytes());
        b[8..16].copy_from_slice(&m.ino.to_le_bytes());
        b[32..40].copy_from_slice(&m.size.to_le_bytes());
        b[40..48].copy_from_slice(&ns(m.atime, m.atime_ns).to_le_bytes());
        let mtime = ns(m.mtime, m.mtime_ns).to_le_bytes();
        b[48..56].copy_from_slice(&mtime);
        b[56..64].copy_from_slice(&mtime);
    }
    b
}

fn file_type(kind: Kind) -> u8 {
    match kind {
        Kind::Dir => DIRECTORY,
        Kind::File => REGULAR_FILE,
        Kind::Symlink => SYMBOLIC_LINK,
        Kind::Other => UNKNOWN,
    }
}

fn stat_of(meta: &libos::fs::Metadata) -> [u8; 64] {
    filestat(file_type(meta.kind), Some(meta))
}

/// What `fd_filestat_get` and `path_filestat_get` say of a path.
fn stat_path(host: &str, slash: bool) -> Result<[u8; 64], i32> {
    let m = libos::fs::metadata(host).map_err(errno)?;
    if slash && !m.is_dir() {
        return Err(ENOTDIR);
    }
    Ok(stat_of(&m))
}

/// Seconds and nanoseconds since the Unix epoch, now (`fstflags` `*_NOW`).
fn now_wall(c: &mut Caller<'_, Wasi>) -> (u64, u32) {
    let ns = crate::wasi::realtime_ns(c.data_mut());
    (ns / 1_000_000_000, (ns % 1_000_000_000) as u32)
}

/// The times `fstflags` asks for: `ATIM` and `ATIM_NOW` together are wrong, as are unknown
/// bits.
pub(crate) type Times = (Option<(u64, u32)>, Option<(u64, u32)>);
fn times(c: &mut Caller<'_, Wasi>, atim: u64, mtim: u64, flags: u32) -> Result<Times, i32> {
    if flags & !(ATIM | ATIM_NOW | MTIM | MTIM_NOW) != 0
        || flags & (ATIM | ATIM_NOW) == ATIM | ATIM_NOW
        || flags & (MTIM | MTIM_NOW) == MTIM | MTIM_NOW
    {
        return Err(EINVAL);
    }
    let now = now_wall(c);
    let split = |ns: u64| (ns / 1_000_000_000, (ns % 1_000_000_000) as u32);
    let pick = |set: u32, set_now: u32, value: u64| {
        if flags & set != 0 {
            Some(split(value))
        } else if flags & set_now != 0 {
            Some(now)
        } else {
            None
        }
    };
    Ok((pick(ATIM, ATIM_NOW, atim), pick(MTIM, MTIM_NOW, mtim)))
}

/// The times of what is at `host`: a symbolic link itself when it is one (ADR-41; the caller
/// followed it already if asked to).
pub(crate) fn set_times_path(host: &str, (atime, mtime): Times) -> i32 {
    if atime.is_none() && mtime.is_none() {
        return libos::fs::metadata(host).map_or_else(errno, |_| SUCCESS);
    }
    match File::open_flags(host, abi::fs::open::LINK) {
        Ok(mut f) => f.set_times(atime, mtime).map_or_else(errno, |()| SUCCESS),
        Err(e) => errno(e),
    }
}

/// Reads into the module's iovecs from `read` (which returns what it read, 0 at the end);
/// stops at a short read. The total.
fn read_into(
    c: &mut Caller<'_, Wasi>,
    list: Vec<(u32, u32)>,
    mut read: impl FnMut(&mut Caller<'_, Wasi>, &mut [u8]) -> Result<usize, i32>,
) -> Result<u32, i32> {
    let mut total = 0u32;
    for (at, len) in list {
        let mut buf = vec![0u8; len as usize];
        let got = read(c, &mut buf)?;
        if !put(c, at, &buf[..got]) {
            return Err(EFAULT);
        }
        total += got as u32;
        if got < len as usize {
            break;
        }
    }
    Ok(total)
}

/// The module's iovecs, gathered.
fn gather(c: &Caller<'_, Wasi>, iovs: u32, n: u32) -> Result<Vec<u8>, i32> {
    let list = iovecs(c, iovs, n).ok_or(EFAULT)?;
    let mut data = Vec::new();
    for (at, len) in list {
        data.extend(get_bytes(c, at, len).ok_or(EFAULT)?);
    }
    Ok(data)
}

/// Reads from a descriptor at its position (stdin, a file, a socket).
fn read_fd(c: &mut Caller<'_, Wasi>, fd: u32, buf: &mut [u8]) -> Result<usize, i32> {
    let desc = c.data_mut().files.desc(fd).ok_or(EBADF)?;
    let nonblock = desc.flags & FD_NONBLOCK != 0;
    match &mut desc.entry {
        Entry::Stdio(0) => {
            if nonblock {
                let mut p = [PollFd::new(Source::Stdin, libos::poll::READ)];
                if libos::poll(&mut p, Some(core::time::Duration::ZERO)).map_err(errno)? == 0 {
                    return Err(EAGAIN);
                }
            }
            libos::read_stdin(buf).map_err(errno)
        }
        Entry::Stdio(_) => Err(EBADF),
        Entry::File {
            file, pos, read, ..
        } => {
            if !*read {
                return Err(EBADF);
            }
            let k = file.read(buf).map_err(errno)?;
            *pos += k as u64;
            Ok(k)
        }
        Entry::Stream(s) => s.read(buf).map_err(errno),
        Entry::Dir { .. } => Err(EISDIR),
        Entry::Listener(_) => Err(ENOTCONN),
    }
}

/// Writes all of `data` to a descriptor (stdout, stderr, a file, a socket); a socket that does
/// not block takes what it can. How much was written.
fn write_fd(c: &mut Caller<'_, Wasi>, fd: u32, data: &[u8]) -> Result<usize, i32> {
    let desc = c.data_mut().files.desc(fd).ok_or(EBADF)?;
    let flags = desc.flags;
    match &mut desc.entry {
        Entry::Stdio(n @ (1 | 2)) => libos::stdio::write_fd(*n, data).map(|()| data.len()),
        Entry::Stdio(_) => return Err(EBADF),
        Entry::File {
            file, pos, write, ..
        } => {
            if !*write {
                return Err(EBADF);
            }
            file.write_all(data).map_err(errno)?;
            // With APPEND, `fs` wrote at the end: the position is there now.
            *pos = if flags & FD_APPEND != 0 {
                file.metadata().map_err(errno)?.size
            } else {
                *pos + data.len() as u64
            };
            if flags & (FD_SYNC | FD_DSYNC | FD_RSYNC) != 0 {
                libos::fs::sync().map_err(errno)?;
            }
            Ok(data.len())
        }
        Entry::Stream(s) if flags & FD_NONBLOCK != 0 && !data.is_empty() => s.write(data),
        Entry::Stream(s) => s.write_all(data).map(|()| data.len()),
        Entry::Dir { .. } => return Err(EISDIR),
        Entry::Listener(_) => return Err(ENOTCONN),
    }
    .map_err(errno)
}

/// The type of stdin, stdout or stderr: a terminal (the console or SSH's pty), or a file or
/// pipe (not a terminal: `isatty` says no, and programs print for a program to read).
fn stdio_type(n: usize) -> u8 {
    match libos::stdio::fd(n) {
        libos::stdio::Fd::Console => CHARACTER_DEVICE,
        libos::stdio::Fd::Fs(_) => UNKNOWN,
    }
}

/// What `fd_fdstat_get` says: type, flags, rights base and inheriting.
fn fdstat(d: &Desc) -> (u8, u64, u64) {
    match &d.entry {
        Entry::Stdio(n) => (stdio_type(*n), right::STDIO, 0),
        Entry::Dir { .. } => (DIRECTORY, right::DIR, right::DIR | right::FILE),
        Entry::File { read, write, .. } => {
            let mut r = right::FILE;
            if !read {
                r &= !right::FD_READ;
            }
            if !write {
                r &= !(right::FD_WRITE | right::FD_ALLOCATE | right::FD_FILESTAT_SET_SIZE);
            }
            (REGULAR_FILE, r, 0)
        }
        Entry::Listener(_) | Entry::Stream(_) => (SOCKET_STREAM, right::SOCKET, 0),
    }
}

pub fn define(l: &mut Linker<Wasi>) -> Result<(), crate::engine::LinkError> {
    l.func_wrap(
        WASI,
        "fd_prestat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, out: u32| {
            let files = &mut c.data_mut().files;
            let root = match files.get(fd) {
                Some(Entry::Dir {
                    root,
                    preopen: true,
                    ..
                }) => *root,
                // Not a preopen: EBADF, which ends wasi-libc's scan of the preopens (any other
                // errno makes it exit with code 71: a listener at fd 4 ended web.wasm so).
                _ => return EBADF,
            };
            let len = files.roots[root].1.len() as u32;
            let mut b = [0u8; 8];
            b[4..].copy_from_slice(&len.to_le_bytes());
            reply(&mut c, out, &b)
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_prestat_dir_name",
        |mut c: Caller<'_, Wasi>, fd: u32, at: u32, len: u32| {
            let files = &mut c.data_mut().files;
            let root = match files.get(fd) {
                Some(Entry::Dir {
                    root,
                    preopen: true,
                    ..
                }) => *root,
                // Not a preopen: EBADF, which ends wasi-libc's scan of the preopens (any other
                // errno makes it exit with code 71: a listener at fd 4 ended web.wasm so).
                _ => return EBADF,
            };
            let name = files.roots[root].1.clone();
            if (len as usize) < name.len() {
                return ENAMETOOLONG;
            }
            reply(&mut c, at, name.as_bytes())
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_fdstat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, out: u32| {
            let Some(d) = c.data_mut().files.desc(fd) else {
                return EBADF;
            };
            let (filetype, base, inheriting) = fdstat(d);
            let mut b = [0u8; 24];
            b[0] = filetype;
            b[2..4].copy_from_slice(&d.flags.to_le_bytes());
            b[8..16].copy_from_slice(&base.to_le_bytes());
            b[16..24].copy_from_slice(&inheriting.to_le_bytes());
            reply(&mut c, out, &b)
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_fdstat_set_flags",
        |mut c: Caller<'_, Wasi>, fd: u32, flags: u32| {
            let Ok(flags) = u16::try_from(flags).map_err(drop).and_then(|f| match f {
                f if f & !FD_ALL != 0 => Err(()),
                f => Ok(f),
            }) else {
                return EINVAL;
            };
            let Some(d) = c.data_mut().files.desc(fd) else {
                return EBADF;
            };
            let nonblock = flags & FD_NONBLOCK != 0;
            let done = match &mut d.entry {
                Entry::File { file, .. } => file.set_append(flags & FD_APPEND != 0),
                Entry::Stream(s) => s.set_nonblocking(nonblock),
                Entry::Listener(s) => s.set_nonblocking(nonblock),
                Entry::Stdio(_) | Entry::Dir { .. } => Ok(()),
            };
            match done {
                Ok(()) => {
                    d.flags = flags;
                    SUCCESS
                }
                Err(e) => errno(e),
            }
        },
    )?;
    // Rights are not narrowed here: what a descriptor may do is decided by what it was opened
    // for and by `fs` (as wasmtime, which answers the same).
    l.func_wrap(
        WASI,
        "fd_fdstat_set_rights",
        |mut c: Caller<'_, Wasi>, fd: u32, _base: u64, _inheriting: u64| {
            if c.data_mut().files.desc(fd).is_some() {
                ENOTSUP
            } else {
                EBADF
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_filestat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, out: u32| {
            let files = &mut c.data_mut().files;
            let stat = match files.get(fd) {
                Some(Entry::Stdio(n)) => Ok(filestat(stdio_type(*n), None)),
                Some(Entry::File { file, .. }) => {
                    file.metadata().map(|m| stat_of(&m)).map_err(errno)
                }
                Some(Entry::Dir { root, rel, .. }) => {
                    let (root, rel) = (*root, rel.clone());
                    stat_path(&files.host(root, &rel), false)
                }
                Some(_) => Ok(filestat(SOCKET_STREAM, None)),
                None => Err(EBADF),
            };
            match stat {
                Ok(s) => reply(&mut c, out, &s),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_filestat_set_size",
        |mut c: Caller<'_, Wasi>, fd: u32, size: u64| match c.data_mut().files.get(fd) {
            Some(Entry::File { file, write, .. }) => {
                if !*write {
                    return EBADF;
                }
                match file.set_len(size) {
                    Ok(()) => SUCCESS,
                    Err(libos::Error::TooLarge) => EFBIG,
                    Err(e) => errno(e),
                }
            }
            Some(Entry::Dir { .. }) => EISDIR,
            Some(_) => EINVAL,
            None => EBADF,
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_allocate",
        |mut c: Caller<'_, Wasi>, fd: u32, offset: u64, len: u64| {
            let Some(end) = offset.checked_add(len) else {
                return EFBIG;
            };
            match c.data_mut().files.get(fd) {
                Some(Entry::File { file, write, .. }) => {
                    if !*write {
                        return EBADF;
                    }
                    // seOS gives a file its blocks as it is written: room is only the size.
                    match file.metadata() {
                        Ok(m) if m.size >= end => SUCCESS,
                        Ok(_) => match file.set_len(end) {
                            Ok(()) => SUCCESS,
                            Err(libos::Error::TooLarge) => EFBIG,
                            Err(e) => errno(e),
                        },
                        Err(e) => errno(e),
                    }
                }
                Some(Entry::Dir { .. }) => EISDIR,
                Some(_) => ESPIPE,
                None => EBADF,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_advise",
        |mut c: Caller<'_, Wasi>, fd: u32, _offset: u64, _len: u64, advice: u32| {
            // A hint only (normal, sequential, random, will need, won't need, no reuse).
            if advice > 5 {
                return EINVAL;
            }
            match c.data_mut().files.get(fd) {
                Some(Entry::File { .. }) => SUCCESS,
                Some(Entry::Dir { .. }) => EISDIR,
                Some(_) => ESPIPE,
                None => EBADF,
            }
        },
    )?;
    for name in ["fd_sync", "fd_datasync"] {
        l.func_wrap(WASI, name, |mut c: Caller<'_, Wasi>, fd: u32| {
            refuel(&mut c);
            match c.data_mut().files.get(fd) {
                Some(Entry::File { .. } | Entry::Dir { .. }) => {
                    libos::fs::sync().map_or_else(errno, |()| SUCCESS)
                }
                Some(_) => EINVAL,
                None => EBADF,
            }
        })?;
    }
    l.func_wrap(
        WASI,
        "fd_filestat_set_times",
        |mut c: Caller<'_, Wasi>, fd: u32, atim: u64, mtim: u64, flags: u32| {
            let t = match times(&mut c, atim, mtim, flags) {
                Ok(t) => t,
                Err(e) => return e,
            };
            let files = &mut c.data_mut().files;
            match files.get(fd) {
                Some(Entry::File { file, .. }) => {
                    if t.0.is_none() && t.1.is_none() {
                        return SUCCESS;
                    }
                    file.set_times(t.0, t.1).map_or_else(errno, |()| SUCCESS)
                }
                Some(Entry::Dir { root, rel, .. }) => {
                    let (root, rel) = (*root, rel.clone());
                    set_times_path(&files.host(root, &rel), t)
                }
                Some(_) => EBADF,
                None => EBADF,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "path_filestat_get",
        |mut c: Caller<'_, Wasi>, fd: u32, flags: u32, at: u32, len: u32, out: u32| {
            let r = match path_at(&mut c, fd, at, len, flags & LOOKUP_FOLLOW != 0) {
                Ok(r) => r,
                Err(e) => return e,
            };
            match stat_path(&r.host, r.slash) {
                Ok(s) => reply(&mut c, out, &s),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "path_filestat_set_times",
        |mut c: Caller<'_, Wasi>,
         fd: u32,
         flags: u32,
         at: u32,
         len: u32,
         atim: u64,
         mtim: u64,
         fst: u32| {
            let r = match path_at(&mut c, fd, at, len, flags & LOOKUP_FOLLOW != 0) {
                Ok(r) => r,
                Err(e) => return e,
            };
            match times(&mut c, atim, mtim, fst) {
                Ok(t) => set_times_path(&r.host, t),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "path_open",
        |mut c: Caller<'_, Wasi>,
         dirfd: u32,
         dirflags: u32,
         at: u32,
         len: u32,
         oflags: u32,
         rights: u64,
         _inheriting: u64,
         fdflags: u32,
         out: u32| {
            // Without `LOOKUP_FOLLOW`, a symbolic link last is not opened: `fs` answers `Loop`
            // (ELOOP), or the checks below `ENOTDIR` for a directory wanted.
            let r = match path_at(&mut c, dirfd, at, len, dirflags & LOOKUP_FOLLOW != 0) {
                Ok(r) => r,
                Err(e) => return e,
            };
            let Ok(fdflags) = u16::try_from(fdflags).map_err(drop).and_then(|f| match f {
                f if f & !FD_ALL != 0 => Err(()),
                f => Ok(f),
            }) else {
                return EINVAL;
            };
            let (read, write) = (rights & right::FD_READ != 0, rights & right::FD_WRITE != 0);
            match open(r, oflags, read, write, fdflags & FD_APPEND != 0) {
                Ok(entry) => give(&mut c, entry, fdflags, out),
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
            // stdin and sockets read once: waiting for more could wait for ever.
            let once = !matches!(c.data_mut().files.get(fd), Some(Entry::File { .. }));
            let mut first = true;
            let total = read_into(&mut c, list, |c, buf| {
                if once && !first {
                    return Ok(0);
                }
                first = false;
                read_fd(c, fd, buf)
            });
            match total {
                Ok(t) => reply(&mut c, out, &t.to_le_bytes()),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_write",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, out: u32| {
            refuel(&mut c);
            let data = match gather(&c, iovs, n) {
                Ok(d) => d,
                Err(e) => return e,
            };
            match write_fd(&mut c, fd, &data) {
                Ok(k) => reply(&mut c, out, &(k as u32).to_le_bytes()),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_pread",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, offset: u64, out: u32| {
            refuel(&mut c);
            let Some(list) = iovecs(&c, iovs, n) else {
                return EFAULT;
            };
            let pos = match c.data_mut().files.get(fd) {
                Some(Entry::File {
                    file, pos, read, ..
                }) => {
                    if !*read {
                        return EBADF;
                    }
                    if let Err(e) = file.seek(offset) {
                        return errno(e);
                    }
                    *pos
                }
                Some(Entry::Dir { .. }) => return EISDIR,
                Some(_) => return ESPIPE,
                None => return EBADF,
            };
            let total = read_into(&mut c, list, |c, buf| match c.data_mut().files.get(fd) {
                Some(Entry::File { file, .. }) => file.read(buf).map_err(errno),
                _ => Err(EBADF),
            });
            // The position is the descriptor's, not this call's.
            if let Some(Entry::File { file, .. }) = c.data_mut().files.get(fd) {
                let _ = file.seek(pos);
            }
            match total {
                Ok(t) => reply(&mut c, out, &t.to_le_bytes()),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_pwrite",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, offset: u64, out: u32| {
            refuel(&mut c);
            let data = match gather(&c, iovs, n) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let done = match c.data_mut().files.get(fd) {
                // With APPEND, `fs` writes at the end, as Linux does.
                Some(Entry::File {
                    file, pos, write, ..
                }) => {
                    if !*write {
                        return EBADF;
                    }
                    let pos = *pos;
                    let r = file.seek(offset).and_then(|()| file.write_all(&data));
                    let _ = file.seek(pos);
                    r.map_err(errno)
                }
                Some(Entry::Dir { .. }) => Err(EISDIR),
                Some(_) => Err(ESPIPE),
                None => Err(EBADF),
            };
            match done {
                Ok(()) => reply(&mut c, out, &(data.len() as u32).to_le_bytes()),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_seek",
        |mut c: Caller<'_, Wasi>, fd: u32, offset: i64, whence: u32, out: u32| {
            let (file, pos) = match c.data_mut().files.get(fd) {
                Some(Entry::File { file, pos, .. }) => (file, pos),
                Some(Entry::Dir { .. }) => return EISDIR,
                Some(_) => return ESPIPE,
                None => return EBADF,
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
            reply(&mut c, out, &(new as u64).to_le_bytes())
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_tell",
        |mut c: Caller<'_, Wasi>, fd: u32, out: u32| {
            let pos = match c.data_mut().files.get(fd) {
                Some(Entry::File { pos, .. }) => *pos,
                Some(Entry::Dir { .. }) => return EISDIR,
                Some(_) => return ESPIPE,
                None => return EBADF,
            };
            reply(&mut c, out, &pos.to_le_bytes())
        },
    )?;
    l.func_wrap(WASI, "fd_close", |mut c: Caller<'_, Wasi>, fd: u32| match c
        .data_mut()
        .files
        .fds
        .get_mut(fd as usize)
    {
        Some(slot @ Some(_)) => {
            *slot = None;
            SUCCESS
        }
        _ => EBADF,
    })?;
    l.func_wrap(
        WASI,
        "fd_renumber",
        |mut c: Caller<'_, Wasi>, from: u32, to: u32| {
            let fds = &mut c.data_mut().files.fds;
            let open = |fd: u32| fds.get(fd as usize).is_some_and(Option::is_some);
            if !open(from) || !open(to) {
                return EBADF;
            }
            if from != to {
                // What was at `to` closes, as `dup2` does.
                fds[to as usize] = fds[from as usize].take();
            }
            SUCCESS
        },
    )?;
    l.func_wrap(
        WASI,
        "fd_readdir",
        |mut c: Caller<'_, Wasi>, fd: u32, buf: u32, len: u32, cookie: u64, out: u32| {
            refuel(&mut c);
            let files = &mut c.data_mut().files;
            let host = match files.get(fd) {
                Some(Entry::Dir { root, rel, .. }) => {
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
                d[8..16].copy_from_slice(&e.ino.to_le_bytes());
                d[16..20].copy_from_slice(&(e.name.len() as u32).to_le_bytes());
                d[20] = file_type(e.kind);
                bytes.extend_from_slice(&d);
                bytes.extend_from_slice(e.name.as_bytes());
            }
            bytes.truncate(len as usize);
            if put(&mut c, buf, &bytes) {
                reply(&mut c, out, &(bytes.len() as u32).to_le_bytes())
            } else {
                EFAULT
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "path_create_directory",
        |mut c: Caller<'_, Wasi>, fd: u32, at: u32, len: u32| match path_at(
            &mut c, fd, at, len, false,
        ) {
            Ok(r) => create_dir(&r).map_or_else(|e| e, |()| SUCCESS),
            Err(e) => e,
        },
    )?;
    l.func_wrap(
        WASI,
        "path_remove_directory",
        |mut c: Caller<'_, Wasi>, fd: u32, at: u32, len: u32| match path_at(
            &mut c, fd, at, len, false,
        ) {
            Ok(r) => remove_dir(&r).map_or_else(|e| e, |()| SUCCESS),
            Err(e) => e,
        },
    )?;
    l.func_wrap(
        WASI,
        "path_unlink_file",
        |mut c: Caller<'_, Wasi>, fd: u32, at: u32, len: u32| match path_at(
            &mut c, fd, at, len, false,
        ) {
            Ok(r) => unlink(&r).map_or_else(|e| e, |()| SUCCESS),
            Err(e) => e,
        },
    )?;
    l.func_wrap(
        WASI,
        "path_rename",
        |mut c: Caller<'_, Wasi>,
         fd: u32,
         at: u32,
         len: u32,
         to_fd: u32,
         to_at: u32,
         to_len: u32| {
            // A symbolic link is renamed itself, never what it names.
            let (from, to) = match (
                path_at(&mut c, fd, at, len, false),
                path_at(&mut c, to_fd, to_at, to_len, false),
            ) {
                (Ok(f), Ok(t)) => (f, t),
                (Err(e), _) | (_, Err(e)) => return e,
            };
            rename(&from, &to).map_or_else(|e| e, |()| SUCCESS)
        },
    )?;
    // ADR-41: links. A hard link names the file (or symbolic link) itself: following one
    // first is refused, as wasmtime refuses it.
    l.func_wrap(
        WASI,
        "path_link",
        |mut c: Caller<'_, Wasi>,
         fd: u32,
         flags: u32,
         at: u32,
         len: u32,
         to_fd: u32,
         to_at: u32,
         to_len: u32| {
            if flags & LOOKUP_FOLLOW != 0 {
                return EINVAL;
            }
            let (from, to) = match (
                path_at(&mut c, fd, at, len, false),
                path_at(&mut c, to_fd, to_at, to_len, false),
            ) {
                (Ok(f), Ok(t)) => (f, t),
                (Err(e), _) | (_, Err(e)) => return e,
            };
            link(&from, &to).map_or_else(|e| e, |()| SUCCESS)
        },
    )?;
    l.func_wrap(
        WASI,
        "path_symlink",
        |mut c: Caller<'_, Wasi>, target_at: u32, target_len: u32, fd: u32, at: u32, len: u32| {
            let target = match get_str(&c, target_at, target_len) {
                Ok(t) => t,
                Err(e) => return e,
            };
            // The target is checked first, as.
            if let Err(e) = symlink_target(&target) {
                return e;
            }
            match path_at(&mut c, fd, at, len, false) {
                Ok(r) => symlink(&target, &r).map_or_else(|e| e, |()| SUCCESS),
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "path_readlink",
        |mut c: Caller<'_, Wasi>, fd: u32, at: u32, len: u32, buf: u32, buf_len: u32, out: u32| {
            let r = match path_at(&mut c, fd, at, len, false) {
                Ok(r) => r,
                Err(e) => return e,
            };
            // Not a link: `EINVAL`. A buffer too small takes what fits, as POSIX says.
            match libos::fs::read_link(&r.host) {
                Ok(target) => {
                    let n = target.len().min(buf_len as usize);
                    if !put(&mut c, buf, &target.as_bytes()[..n]) {
                        return EFAULT;
                    }
                    reply(&mut c, out, &(n as u32).to_le_bytes())
                }
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "poll_oneoff",
        |mut c: Caller<'_, Wasi>, subs: u32, events: u32, n: u32, out: u32| {
            refuel(&mut c);
            poll_oneoff(&mut c, subs, events, n, out)
        },
    )?;
    define_sockets(l)
}

/// What `path_open` (and Preview 2's `open-at`) opens at `r`: a directory, or a file for reading
/// and/or writing; `oflags` as WASI's (`O_CREAT`...), `append` for `FD_APPEND`.
pub(crate) fn open(
    r: Resolved,
    oflags: u32,
    read: bool,
    write: bool,
    append: bool,
) -> Result<Entry, i32> {
    let meta = libos::fs::metadata(&r.host);
    let is_dir = meta.as_ref().is_ok_and(|m| m.is_dir());
    let exists = meta.is_ok();
    if is_dir {
        if oflags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
            return Err(EEXIST);
        }
        if oflags & O_TRUNC != 0 || write {
            return Err(EISDIR);
        }
        return Ok(Entry::Dir {
            root: r.root,
            rel: r.rel,
            preopen: false,
        });
    }
    if oflags & O_DIRECTORY != 0 || r.slash {
        return Err(if exists { ENOTDIR } else { ENOENT });
    }
    use abi::fs::open;
    let creating = oflags & O_CREAT != 0 && (!exists || oflags & O_EXCL != 0);
    let mut flags = 0;
    // `fs` creates and empties through a handle open for writing only.
    if write || creating || oflags & O_TRUNC != 0 {
        flags |= open::WRITE;
    }
    if oflags & O_CREAT != 0 && flags & open::WRITE != 0 {
        flags |= open::CREATE;
    }
    if oflags & O_TRUNC != 0 {
        flags |= open::TRUNCATE;
    }
    if oflags & O_EXCL != 0 {
        flags |= open::EXCLUSIVE;
    }
    if append {
        flags |= open::APPEND;
    }
    let file = File::open_flags(&r.host, flags).map_err(errno)?;
    Ok(Entry::File {
        file,
        pos: 0,
        read,
        write,
    })
}

pub(crate) fn create_dir(r: &Resolved) -> Result<(), i32> {
    if r.rel.is_empty() {
        return Err(EEXIST);
    }
    libos::fs::create_dir(&r.host).map_err(errno)
}

pub(crate) fn remove_dir(r: &Resolved) -> Result<(), i32> {
    // The given directory itself is not the module's to remove.
    if r.rel.is_empty() {
        return Err(ENOTCAPABLE);
    }
    libos::fs::remove_dir(&r.host).map_err(errno)
}

pub(crate) fn unlink(r: &Resolved) -> Result<(), i32> {
    if r.rel.is_empty() {
        return Err(ENOTCAPABLE);
    }
    match libos::fs::metadata(&r.host).map_err(errno)? {
        m if m.is_dir() => Err(EISDIR),
        _ if r.slash => Err(ENOTDIR),
        _ => libos::fs::remove_file(&r.host).map_err(errno),
    }
}

pub(crate) fn rename(from: &Resolved, to: &Resolved) -> Result<(), i32> {
    if from.rel.is_empty() || to.rel.is_empty() {
        return Err(ENOTCAPABLE);
    }
    match libos::fs::metadata(&from.host).map_err(errno)? {
        m if !m.is_dir() && (from.slash || to.slash) => Err(ENOTDIR),
        _ => libos::fs::rename(&from.host, &to.host).map_err(errno),
    }
}

pub(crate) fn link(from: &Resolved, to: &Resolved) -> Result<(), i32> {
    new_name(to)?;
    match libos::fs::metadata(&from.host).map_err(errno)? {
        m if from.slash && !m.is_dir() => Err(ENOTDIR),
        _ => libos::fs::hard_link(&from.host, &to.host).map_err(errno),
    }
}

/// A symbolic link at `r` to `target`. Never followed out of a directory given
/// (`sandbox::follow`), and refused now if absolute, as wasmtime refuses it: it would name
/// nothing a module holds.
pub(crate) fn symlink(target: &str, r: &Resolved) -> Result<(), i32> {
    symlink_target(target)?;
    new_name(r)?;
    libos::fs::symlink(target, &r.host).map_err(errno)
}

pub(crate) fn symlink_target(target: &str) -> Result<(), i32> {
    if target.contains('\0') {
        return Err(EINVAL);
    }
    if target.is_empty() {
        return Err(ENOENT);
    }
    if target.starts_with('/') {
        return Err(ENOTCAPABLE);
    }
    Ok(())
}

/// Whether a link (symbolic or hard) may be made at `r`: not the directory given itself, and a
/// name ending in `/` names a directory, which a link cannot be (as Linux answers).
pub(crate) fn new_name(r: &Resolved) -> Result<(), i32> {
    if r.rel.is_empty() {
        return Err(EEXIST);
    }
    if r.slash {
        return Err(match libos::fs::metadata(&r.host) {
            Ok(m) if m.is_dir() => EEXIST,
            Ok(_) => ENOTDIR,
            Err(_) => ENOENT,
        });
    }
    Ok(())
}

/// One subscription of `poll_oneoff`.
enum Sub {
    /// Userdata and the time to wait (ns).
    Clock(u64, u64),
    /// Userdata, event type, and what to wait on (`None`: an event already, with its errno
    /// and byte count).
    Fd(u64, u8, Result<Source, (i32, u64)>),
}

/// `poll_oneoff`: clocks, and reading or writing on descriptors. Files and stdout are always
/// ready; stdin and sockets are waited on with `libos::poll`, until the first clock.
fn poll_oneoff(c: &mut Caller<'_, Wasi>, subs: u32, events: u32, n: u32, out: u32) -> i32 {
    if n == 0 {
        return EINVAL;
    }
    let mut list = Vec::new();
    for i in 0..n {
        let Some(s) = get_bytes(c, subs + i * 48, 48) else {
            return EFAULT;
        };
        let word = |at: usize| u64::from_le_bytes(s[at..at + 8].try_into().unwrap());
        let userdata = word(0);
        match s[8] {
            0 => {
                let (timeout, abstime) = (word(24), u16::from_le_bytes([s[40], s[41]]) & 1 != 0);
                let wait = if abstime {
                    timeout.saturating_sub(crate::wasi::clock_ns(c.data_mut(), word(16) as u32))
                } else {
                    timeout
                };
                list.push(Sub::Clock(userdata, wait));
            }
            kind @ (EVENT_FD_READ | EVENT_FD_WRITE) => {
                let fd = u32::from_le_bytes(s[16..20].try_into().unwrap());
                let read = kind == EVENT_FD_READ;
                let source = match c.data_mut().files.get(fd) {
                    None => Err((EBADF, 0)),
                    Some(Entry::Stdio(0)) if read => Ok(Source::Stdin),
                    Some(Entry::Stdio(1 | 2)) if !read => Err((SUCCESS, 0)),
                    Some(Entry::Stdio(_)) => Err((EBADF, 0)),
                    Some(Entry::File { file, pos, .. }) => {
                        let left = if read {
                            file.metadata().map_or(0, |m| m.size.saturating_sub(*pos))
                        } else {
                            0
                        };
                        Err((SUCCESS, left))
                    }
                    Some(Entry::Dir { .. }) => Err((EISDIR, 0)),
                    Some(Entry::Stream(s)) => Ok(s.source()),
                    Some(Entry::Listener(l)) if read => Ok(l.source()),
                    Some(Entry::Listener(_)) => Err((ENOTCONN, 0)),
                };
                list.push(Sub::Fd(userdata, kind, source));
            }
            _ => return EINVAL,
        }
    }
    let event = |userdata: u64, kind: u8, err: i32, nbytes: u64, flags: u16| {
        let mut e = [0u8; 32];
        e[0..8].copy_from_slice(&userdata.to_le_bytes());
        e[8..10].copy_from_slice(&(err as u16).to_le_bytes());
        e[10] = kind;
        e[16..24].copy_from_slice(&nbytes.to_le_bytes());
        e[24..26].copy_from_slice(&flags.to_le_bytes());
        e
    };
    let mut ready: Vec<[u8; 32]> = list
        .iter()
        .filter_map(|s| match s {
            Sub::Fd(u, k, Err((err, nbytes))) => Some(event(*u, *k, *err, *nbytes, 0)),
            _ => None,
        })
        .collect();
    let first_clock = list
        .iter()
        .filter_map(|s| match s {
            Sub::Clock(u, w) => Some((*u, *w)),
            _ => None,
        })
        .min_by_key(|&(_, w)| w);
    let mut waits: Vec<(u64, u8, PollFd)> = list
        .iter()
        .filter_map(|s| match s {
            Sub::Fd(u, k, Ok(src)) => {
                let ev = if *k == EVENT_FD_READ {
                    libos::poll::READ
                } else {
                    libos::poll::WRITE
                };
                Some((*u, *k, PollFd::new(*src, ev)))
            }
            _ => None,
        })
        .collect();
    if !waits.is_empty() {
        // Something is ready already: only look. Else wait until the first clock.
        let timeout = if !ready.is_empty() {
            Some(core::time::Duration::ZERO)
        } else {
            first_clock.map(|(_, w)| core::time::Duration::from_nanos(w))
        };
        let mut fds: Vec<PollFd> = waits.iter().map(|w| w.2).collect();
        if let Err(e) = libos::poll(&mut fds, timeout) {
            return errno(e);
        }
        for (w, fd) in waits.iter_mut().zip(fds) {
            if fd.ready != 0 {
                let hup = if fd.ready & libos::poll::HUP != 0 {
                    EVENT_HANGUP
                } else {
                    0
                };
                ready.push(event(w.0, w.1, SUCCESS, 1, hup));
            }
        }
    }
    if ready.is_empty() {
        let Some((userdata, wait)) = first_clock else {
            return EINVAL;
        };
        if waits.is_empty() {
            let _ = libos::sleep(core::time::Duration::from_nanos(wait));
        }
        ready.push(event(userdata, EVENT_CLOCK, SUCCESS, 0, 0));
    }
    for (i, e) in ready.iter().enumerate() {
        if !put(c, events + i as u32 * 32, e) {
            return EFAULT;
        }
    }
    reply(c, out, &(ready.len() as u32).to_le_bytes())
}

/// Gives `entry` a descriptor and writes it at `out`.
fn give(c: &mut Caller<'_, Wasi>, entry: Entry, flags: u16, out: u32) -> i32 {
    match c.data_mut().files.add(entry, flags) {
        Ok(fd) => reply(c, out, &fd.to_le_bytes()),
        Err(e) => e,
    }
}

fn define_sockets(l: &mut Linker<Wasi>) -> Result<(), crate::engine::LinkError> {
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
            if !c.data().files.grants.may_listen(sandbox::Proto::Tcp, port) {
                return EACCES;
            }
            match TcpListener::bind(port) {
                Ok(l) => give(&mut c, Entry::Listener(l), 0, out),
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
            if !c
                .data()
                .files
                .grants
                .may_connect(sandbox::Proto::Tcp, &host, port)
            {
                return EACCES;
            }
            match TcpStream::connect_host(&host, port, None) {
                Ok(s) => give(&mut c, Entry::Stream(s), 0, out),
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "sock_accept",
        |mut c: Caller<'_, Wasi>, fd: u32, flags: u32, out: u32| {
            refuel(&mut c);
            let flags = flags as u16;
            if flags & !FD_NONBLOCK != 0 {
                return EINVAL;
            }
            let got = match c.data_mut().files.get(fd) {
                Some(Entry::Listener(l)) => l.accept(),
                Some(_) => return ENOTSOCK,
                None => return EBADF,
            };
            match got {
                Ok((s, _)) => {
                    if flags & FD_NONBLOCK != 0
                        && let Err(e) = s.set_nonblocking(true)
                    {
                        return errno(e);
                    }
                    give(&mut c, Entry::Stream(s), flags, out)
                }
                Err(e) => errno(e),
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "sock_recv",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, flags: u32, out: u32, oflags: u32| {
            refuel(&mut c);
            // Peeking is not offered; WAITALL reads until the iovecs are full or the peer ends.
            if flags & !(RECV_PEEK | RECV_WAITALL) != 0 {
                return EINVAL;
            }
            if flags & RECV_PEEK != 0 {
                return ENOTSUP;
            }
            match c.data_mut().files.get(fd) {
                Some(Entry::Stream(_)) => {}
                Some(Entry::Listener(_)) => return ENOTCONN,
                Some(_) => return ENOTSOCK,
                None => return EBADF,
            }
            let Some(list) = iovecs(&c, iovs, n) else {
                return EFAULT;
            };
            let all = flags & RECV_WAITALL != 0;
            let mut first = true;
            let total = read_into(&mut c, list, |c, buf| {
                if !all && !first {
                    return Ok(0);
                }
                first = false;
                if !all {
                    return read_fd(c, fd, buf);
                }
                let mut got = 0;
                while got < buf.len() {
                    match read_fd(c, fd, &mut buf[got..])? {
                        0 => break,
                        k => got += k,
                    }
                }
                Ok(got)
            });
            match total {
                Ok(t) if put(&mut c, out, &t.to_le_bytes()) => {
                    reply(&mut c, oflags, &0u16.to_le_bytes())
                }
                Ok(_) => EFAULT,
                Err(e) => e,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "sock_send",
        |mut c: Caller<'_, Wasi>, fd: u32, iovs: u32, n: u32, _flags: u32, out: u32| {
            refuel(&mut c);
            match c.data_mut().files.get(fd) {
                Some(Entry::Stream(_)) => {}
                Some(Entry::Listener(_)) => return ENOTCONN,
                Some(_) => return ENOTSOCK,
                None => return EBADF,
            }
            let data = match gather(&c, iovs, n) {
                Ok(d) => d,
                Err(e) => return e,
            };
            match write_fd(&mut c, fd, &data) {
                Ok(k) => reply(&mut c, out, &(k as u32).to_le_bytes()),
                Err(e) => e,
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
