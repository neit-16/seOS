//! `fs`: the disk and the file system, one process and one fault domain (ADR-3):
//! the NVMe driver, the block cache, ext2 on the disk's system partition at `/` and a RAM file
//! system at `/tmp`. Files and directories are handles in a per-client table; paths and data
//! travel through the client's session region (docs/ipc/fs.md). Pipes are handles here too
//!: a reader of an empty pipe and a writer of a full one wait (deferred replies). Disk
//! commands complete by interrupt: while some are in flight `fs` waits on its notification, and
//! other requests wait.
#![no_std]
#![no_main]

extern crate alloc;

mod cache;
mod disk;
mod vfs;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::Ordering;

use abi::fs as api;
use libos::{eprintln, println};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status};

use cache::{Cache, View, dma};
use disk::{Disk, wait_disk};
use vfs::{Error, Kind, Owner, RamFs, Stat, Vfs};

libos::entry!(main);

/// Most open handles, all clients together.
const MAX_OPEN: usize = 256;
/// Default cache size: 2 MiB, changed by `cache_kib=` in /etc/fs.
const DEFAULT_CACHE_KIB: usize = 2048;
/// `/tmp`'s file data by default; `tmp_kib=` in `/etc/fs` changes it (room for Wasm
/// modules pushed with `scp`; fs's memory budget in services.conf must hold it).
const TMP_LIMIT: usize = 2 << 20;
const TMP_MAX_KIB: usize = 16 << 10;
/// GPT partition type "Linux file system data", in GPT byte order.
const LINUX_FS: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mount {
    /// The disk's file system at `/`: the data partition on an A/B disk.
    Disk,
    Tmp,
    /// ADR-62: the running system slot, read-only: `/bin`, `/sbin`, `/usr`.
    Sys,
}

/// ADR-62: the directories a system slot holds; the data partition has them empty,
/// but for `/usr/local`, the machine's own programs (`abi::PATH`), which stays there.
const SYSTEM_DIRS: [&str; 3] = ["bin", "sbin", "usr"];

#[derive(Clone)]
struct Open {
    client: u64,
    /// Its user (`ipc::may_take`).
    uid: u32,
    mount: Mount,
    ino: u32,
    pos: u64,
    write: bool,
    /// Every write goes to the end of the file (`open::APPEND`, `SET_APPEND`).
    append: bool,
    dir: bool,
    /// A pipe end: the pipe, and whether this is its write end (`write` says the same).
    pipe: Option<usize>,
}

struct Pipe {
    buf: VecDeque<u8>,
    /// Open read and write ends, shared tokens included.
    readers: u32,
    writers: u32,
}

/// Who is asking: the user id from the badge (ADR-6), its primary group and
/// groups from `/etc/names` and `/etc/groups`.
struct Cred {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
    /// A daemon or a service (`ipc::BADGE_DAEMON`): its share of handles is larger.
    daemon: bool,
}

const ROOT: Cred = Cred {
    uid: 0,
    gid: 0,
    groups: Vec::new(),
    daemon: true,
};
/// The `admin` group of the accounts `xtask` installs: it may read the system log.
const ADMIN_GID: u32 = 10;
const READ: u16 = 4;
const WRITE: u16 = 2;
const SEARCH: u16 = 1;

/// May `c` access `st` for `want` (READ, WRITE, SEARCH, or a sum)? Root may do anything.
fn allowed(c: &Cred, st: &Stat, want: u16) -> bool {
    if c.uid == 0 {
        return true;
    }
    let shift = if st.uid == c.uid {
        6
    } else if st.gid == c.gid || c.groups.contains(&st.gid) {
        3
    } else {
        0
    };
    (st.perm >> shift) & want == want
}

/// User and group tables, read from `/etc/names` (`name:uid:gid:home`, readable by all) and
/// `/etc/groups` (`name:gid:member,member`), and read again after a change under `/etc`.
#[derive(Default)]
struct Users {
    names: Vec<(String, u32, u32)>,
    groups: Vec<(u32, Vec<String>)>,
    stale: bool,
}

impl Users {
    fn parse(names: &str, groups: &str) -> Users {
        let fields = |l: &str| -> Vec<String> { l.split(':').map(String::from).collect() };
        let names = names
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(fields)
            .filter_map(|f| {
                Some((
                    f.first()?.clone(),
                    f.get(1)?.parse().ok()?,
                    f.get(2)?.parse().ok()?,
                ))
            })
            .collect();
        let groups = groups
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(fields)
            .filter_map(|f| {
                let members = f.get(2).map_or(Vec::new(), |m| {
                    m.split(',')
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                });
                Some((f.get(1)?.parse().ok()?, members))
            })
            .collect();
        Users {
            names,
            groups,
            stale: false,
        }
    }

    fn cred(&self, uid: u32) -> Cred {
        let user = self.names.iter().find(|(_, u, _)| *u == uid);
        let gid = user.map_or(uid, |(_, _, g)| *g);
        let groups = match user {
            Some((name, _, _)) => self
                .groups
                .iter()
                .filter(|(_, m)| m.iter().any(|n| n == name))
                .map(|(g, _)| *g)
                .collect(),
            None => Vec::new(),
        };
        Cred {
            uid,
            gid,
            groups,
            daemon: false,
        }
    }
}

/// A handle shared through a token (`SHARE`), waiting to be redeemed by another process.
struct Shared {
    token: u64,
    issuer: u64,
    open: Open,
}

struct Fs {
    disk: Option<ext2::Ext2<View>>,
    /// ADR-62: the running system slot, and the cache both share with the disk.
    sys: Option<vfs::ReadOnly>,
    cache: Option<cache::Shared>,
    /// ADR-64: the A/B disk's raw partitions and the slot running.
    slots: Option<Slots>,
    tmp: RamFs,
    opens: Vec<Option<Open>>,
    /// Files removed while open: freed when their last handle closes.
    orphans: Vec<(Mount, u32)>,
    pipes: Vec<Option<Pipe>>,
    /// `poll::ARM`s not ready yet: client, handle slot, events (ADR-30).
    armed: Vec<(u64, usize, u64)>,
    shared: Vec<Shared>,
    users: Users,
    /// (uptime, wall clock) in seconds when last read from `devices`.
    wall: Cell<(u64, u64)>,
    alarm_set: bool,
    /// How long acting on `init`'s last `NOTIFY_CLIENTS` took, and at most (µs; `NOTIFY_DELAY`).
    notify_delay: (u64, u64),
    /// Started with `--selftest` (test builds): `CRASH` is accepted.
    selftest: bool,
}

/// A file system error, or the caller lacks permission, or a symbolic link stands where a
/// directory or file was wanted (ADR-41: `fs` follows none; `/bin/wasm` follows them inside
/// what a module is given).
#[derive(Debug)]
enum Perm {
    Fs(Error),
    Denied,
    Link,
}

impl From<Error> for Perm {
    fn from(e: Error) -> Perm {
        Perm::Fs(e)
    }
}

fn perm_status(e: Perm) -> Status {
    match e {
        Perm::Fs(e) => to_status(e),
        Perm::Denied => Status::NotPermitted,
        Perm::Link => Status::Loop,
    }
}

fn to_status(e: Error) -> Status {
    match e {
        Error::NotFound => Status::NotFound,
        Error::Exists => Status::Exists,
        Error::NotDir => Status::NotDir,
        Error::IsDir => Status::IsDir,
        Error::NotEmpty => Status::NotEmpty,
        Error::NoSpace => Status::NoSpace,
        Error::NameTooLong | Error::TooLarge => Status::TooLarge,
        Error::Io | Error::Corrupt | Error::Invalid => Status::BadRequest,
        Error::ReadOnly => Status::NotPermitted,
    }
}

fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::File => api::KIND_FILE,
        Kind::Dir => api::KIND_DIR,
        Kind::Symlink => api::KIND_SYMLINK,
        Kind::Other => 0,
    }
}

/// The session region range (`off`, `len`), if it fits.
fn region(off: usize, len: usize) -> Result<core::ops::Range<usize>, Status> {
    off.checked_add(len)
        .filter(|&end| end <= abi::SHM_FS_SIZE)
        .map(|end| off..end)
        .ok_or(Status::TooLarge)
}

fn path_at(shm: &[u8], off: usize, len: usize) -> Result<String, Status> {
    let r = region(off, len)?;
    core::str::from_utf8(&shm[r])
        .map(String::from)
        .map_err(|_| Status::BadRequest)
}

impl Fs {
    /// Seconds since the epoch; asks `devices` again each minute, which picks up SNTP's setting.
    fn now(&self) -> u32 {
        let up = libos::now().as_secs();
        let (at, wall) = self.wall.get();
        if up >= at + 60
            && let Ok(w) = libos::wall_clock()
        {
            self.wall.set((up, w));
            return w as u32;
        }
        (wall + up - at) as u32
    }

    fn vfs(&mut self, m: Mount) -> Result<&mut dyn Vfs, Error> {
        match m {
            Mount::Disk => self
                .disk
                .as_mut()
                .map(|d| d as &mut dyn Vfs)
                .ok_or(Error::NotFound),
            Mount::Tmp => Ok(&mut self.tmp),
            Mount::Sys => self
                .sys
                .as_mut()
                .map(|d| d as &mut dyn Vfs)
                .ok_or(Error::NotFound),
        }
    }

    /// The mount and the components below it of `path` (normalized, taken from `/`). A
    /// system slot's root holds `bin`, `sbin` and `usr` themselves: those paths stay whole.
    fn split(&self, path: &str) -> (Mount, Vec<String>) {
        let norm = cmdline::absolute("/", path);
        let parts: Vec<String> = norm
            .split('/')
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect();
        if parts.first().is_some_and(|p| p == "tmp") {
            (Mount::Tmp, parts[1..].to_vec())
        } else if self.sys.is_some()
            && parts
                .first()
                .is_some_and(|p| SYSTEM_DIRS.contains(&p.as_str()))
            && !(parts[0] == "usr" && parts.get(1).is_some_and(|p| p == "local"))
        {
            (Mount::Sys, parts)
        } else {
            (Mount::Disk, parts)
        }
    }

    /// Follows `parts` from the mount's root; `c` must be allowed to search every directory
    /// on the way (`/tmp` itself is a directory of `/` for that purpose). A symbolic link on
    /// the way is `Perm::Link`: none is followed (ADR-41). The last part may be one.
    fn walk(&mut self, c: &Cred, m: Mount, parts: &[String]) -> Result<u32, Perm> {
        if m != Mount::Disk {
            self.check(c, Mount::Disk, 2, SEARCH)?;
        }
        let fs = self.vfs(m)?;
        let mut ino = fs.root();
        for p in parts {
            let st = fs.stat(ino)?;
            if st.kind == Kind::Symlink {
                return Err(Perm::Link);
            }
            if !allowed(c, &st, SEARCH) {
                return Err(Perm::Denied);
            }
            ino = fs.lookup(ino, p)?;
        }
        Ok(ino)
    }

    /// `Ok` if `c` may access inode `ino` for `want`.
    fn check(&mut self, c: &Cred, m: Mount, ino: u32, want: u16) -> Result<Stat, Perm> {
        let st = self.vfs(m)?.stat(ino)?;
        if allowed(c, &st, want) {
            Ok(st)
        } else {
            Err(Perm::Denied)
        }
    }

    fn resolve(&mut self, c: &Cred, path: &str) -> Result<(Mount, u32), Perm> {
        let (m, parts) = self.split(path);
        Ok((m, self.walk(c, m, &parts)?))
    }

    /// The directory holding the last component of `path`, and that name. A mount's root has
    /// no parent here (`Exists`: it cannot be created, removed or renamed).
    fn parent(&mut self, c: &Cred, path: &str) -> Result<(Mount, u32, String), Perm> {
        let (m, mut parts) = self.split(path);
        let name = parts.pop().ok_or(Error::Exists)?;
        if m == Mount::Disk && parts.is_empty() && name == "tmp" {
            return Err(Error::Exists.into());
        }
        Ok((m, self.walk(c, m, &parts)?, name))
    }

    /// The parent of `path` for adding or removing `name`: write and search permission on it,
    /// and in a sticky directory (`/tmp`) only the owner of the file or directory may remove it.
    fn parent_for_change(
        &mut self,
        c: &Cred,
        path: &str,
        removing: bool,
    ) -> Result<(Mount, u32, String), Perm> {
        let (m, dir, name) = self.parent(c, path)?;
        let dst = self.check(c, m, dir, WRITE | SEARCH)?;
        if removing && dst.perm & 0o1000 != 0 && c.uid != 0 && c.uid != dst.uid {
            let fs = self.vfs(m)?;
            let ino = fs.lookup(dir, &name)?;
            let target = fs.stat(ino)?;
            if target.uid != c.uid {
                return Err(Perm::Denied);
            }
        }
        if path.starts_with("/etc/") || path == "/etc" {
            self.users.stale = true;
        }
        Ok((m, dir, name))
    }

    /// The caller's credentials (user tables read again if `/etc` changed).
    fn cred(&mut self, badge: u64) -> Cred {
        if self.users.stale {
            self.load_users();
        }
        Cred {
            daemon: ipc::badge_daemon(badge),
            ..self.users.cred(ipc::badge_uid(badge) as u32)
        }
    }

    fn load_users(&mut self) {
        let root = Cred {
            uid: 0,
            gid: 0,
            groups: Vec::new(),
            daemon: true,
        };
        let mut read = |p: &str| -> String {
            let Ok((m, ino)) = self.resolve(&root, p) else {
                return String::new();
            };
            let mut buf = alloc::vec![0u8; 64 << 10];
            let n = self
                .vfs(m)
                .and_then(|v| v.read(ino, 0, &mut buf))
                .unwrap_or(0);
            String::from_utf8_lossy(&buf[..n]).into_owned()
        };
        let (names, groups) = (read("/etc/names"), read("/etc/groups"));
        self.users = Users::parse(&names, &groups);
    }

    fn open(&mut self, c: &Cred, client: u64, path: &str, flags: u64) -> Result<u64, Perm> {
        // Before anything is created: a refused open changes nothing.
        self.may_take(client, c.uid, c.daemon)
            .map_err(|_| Perm::Fs(Error::NoSpace))?;
        let now = self.now();
        let write = flags & api::open::WRITE != 0;
        let create = flags & api::open::CREATE != 0;
        let (m, ino) = match self.resolve(c, path) {
            Ok(_) if create && flags & api::open::EXCLUSIVE != 0 => {
                return Err(Error::Exists.into());
            }
            Ok(found) => found,
            Err(Perm::Fs(Error::NotFound)) if create => {
                let (m, dir, name) = self.parent_for_change(c, path, false)?;
                let owner = Owner {
                    uid: c.uid,
                    gid: c.gid,
                    perm: 0o644,
                };
                (m, self.vfs(m)?.create(dir, &name, owner, now)?)
            }
            Err(e) => return Err(e),
        };
        let st = self.vfs(m)?.stat(ino)?;
        let dir = st.kind == Kind::Dir;
        if dir && write {
            return Err(Error::IsDir.into());
        }
        // A symbolic link is opened itself, for its metadata and times, only when asked
        // (`open::LINK`); its target is never what opens (ADR-41).
        if st.kind == Kind::Symlink && (flags & api::open::LINK == 0 || write) {
            return Err(Perm::Link);
        }
        if !allowed(c, &st, if write { WRITE } else { READ }) {
            return Err(Perm::Denied);
        }
        if write && (path.starts_with("/etc/") || path == "/etc") {
            self.users.stale = true;
        }
        if write && flags & api::open::TRUNCATE != 0 && st.size != 0 {
            self.vfs(m)?.truncate(ino, 0, now)?;
        }
        let append = flags & api::open::APPEND != 0;
        let pos = if append { st.size } else { 0 };
        let slot = self
            .opens
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoSpace)?;
        self.opens[slot] = Some(Open {
            client,
            uid: c.uid,
            mount: m,
            ino,
            pos,
            write,
            append,
            dir,
            pipe: None,
        });
        Ok(slot as u64 + 1)
    }

    /// Whether `client` (of user `uid`) may hold one more handle or shared token: its share of
    /// `MAX_OPEN` (ADR-39). A token counts for whoever made it until it is redeemed.
    fn may_take(&self, client: u64, uid: u32, daemon: bool) -> Result<(), Status> {
        let held = self
            .opens
            .iter()
            .flatten()
            .map(|o| (o.client, o.uid))
            .chain(self.shared.iter().map(|s| (s.issuer, s.open.uid)));
        let (mut used, mut mine, mut users) = (0, 0, 0);
        for (c, u) in held {
            used += 1;
            mine += usize::from(c == client);
            users += usize::from(u == uid);
        }
        if ipc::may_take(MAX_OPEN, used, mine, users, uid as u64, daemon) {
            Ok(())
        } else {
            Err(Status::NoSpace)
        }
    }

    /// A free handle slot for `open`; its handle number.
    fn add_open(&mut self, open: Open, daemon: bool) -> Result<u64, Status> {
        self.may_take(open.client, open.uid, daemon)?;
        let slot = self
            .opens
            .iter()
            .position(Option::is_none)
            .ok_or(Status::NoSpace)?;
        self.opens[slot] = Some(open);
        Ok(slot as u64 + 1)
    }

    /// What handle slot `i` is ready for now (`poll::*`): files always; pipe ends when there
    /// is data or room, or the other end is gone.
    fn ready(&self, i: usize) -> u64 {
        use abi::poll::{HUP, READ, WRITE};
        let Some(open) = self.opens.get(i).and_then(Option::as_ref) else {
            return HUP;
        };
        let Some(pipe) = open.pipe.and_then(|p| self.pipes[p].as_ref()) else {
            return if open.pipe.is_some() {
                HUP
            } else {
                READ | WRITE
            };
        };
        if open.write {
            if pipe.readers == 0 {
                HUP
            } else if pipe.buf.len() < api::PIPE_SIZE {
                WRITE
            } else {
                0
            }
        } else if !pipe.buf.is_empty() {
            READ
        } else if pipe.writers == 0 {
            READ | HUP
        } else {
            0
        }
    }

    /// Wakes the clients whose armed handles became ready (ADR-30).
    fn wake_armed(&mut self) {
        let mut armed = core::mem::take(&mut self.armed);
        armed.retain(|&(client, i, events)| {
            let ready = self.ready(i) & (events | abi::poll::HUP) != 0;
            if ready {
                server::ready(client);
            }
            !ready
        });
        self.armed = armed;
    }

    /// Closes handle slot `i` (pipe ends wake whoever waits on the other end).
    fn close(&mut self, i: usize) {
        self.armed.retain(|&(_, j, _)| j != i);
        if let Some(open) = self.opens[i].take() {
            match open.pipe {
                Some(p) => self.release_end(p, open.write),
                None => self.forget(open.mount, open.ino),
            }
        }
    }

    /// Whether a handle (or a token not redeemed yet) still holds file `ino`.
    fn is_open(&self, m: Mount, ino: u32) -> bool {
        let holds = |o: &Open| o.pipe.is_none() && o.mount == m && o.ino == ino;
        self.opens.iter().flatten().any(holds) || self.shared.iter().any(|s| holds(&s.open))
    }

    /// A handle on file `ino` went: if the file was removed while open and nothing holds it
    /// now, it is freed.
    fn forget(&mut self, m: Mount, ino: u32) {
        if !self.orphans.contains(&(m, ino)) || self.is_open(m, ino) {
            return;
        }
        self.orphans.retain(|&o| o != (m, ino));
        let now = self.now();
        if let Err(e) = self.vfs(m).and_then(|fs| fs.release(ino, now)) {
            eprintln!("fs: freeing a removed file: {e:?}");
        }
    }

    /// Removes file `name` from `dir`: at once, or kept for its open handles.
    fn remove_file(&mut self, m: Mount, dir: u32, name: &str, now: u32) -> Result<(), Error> {
        let ino = self.vfs(m)?.lookup(dir, name)?;
        if !self.is_open(m, ino) {
            return self.vfs(m)?.unlink(dir, name, now);
        }
        let ino = self.vfs(m)?.unlink_keep(dir, name, now)?;
        self.orphans.push((m, ino));
        Ok(())
    }

    /// One reference to a pipe end is gone (a closed handle or a dropped token).
    fn release_end(&mut self, p: usize, write: bool) {
        let Some(pipe) = self.pipes[p].as_mut() else {
            return;
        };
        // A reader or writer waiting on the other end learns it through `wake_armed`.
        if write {
            pipe.writers -= 1;
        } else {
            pipe.readers -= 1;
        }
        if pipe.readers == 0 && pipe.writers == 0 {
            self.pipes[p] = None;
        }
    }

    /// `read` and `write` on a pipe end: at once if there is data (or room); else `Pending`
    /// (ADR-50), the handle armed, and the client asks again once `wake_armed` signals it.
    fn pipe_io(&mut self, badge: u64, i: usize, req: Request) -> Reply {
        let open = self.opened(i);
        let (p, write) = (open.pipe.unwrap(), open.write);
        let Ok(r) = region(req.offset as usize, req.len as usize) else {
            return Reply::Now(Response::err(Status::TooLarge));
        };
        match (req.op, write) {
            (Op::Read, false) | (Op::Write, true) => {}
            _ => return Reply::Now(Response::err(Status::NotPermitted)),
        }
        let pipe = self.pipes[p].as_mut().unwrap();
        if write && pipe.readers == 0 {
            return Reply::Now(Response::err(Status::Closed));
        }
        let shm = &mut server::shm(badge)[r.clone()];
        let n = if write {
            let n = shm.len().min(api::PIPE_SIZE - pipe.buf.len());
            pipe.buf.extend(&shm[..n]);
            n
        } else {
            let n = shm.len().min(pipe.buf.len());
            for (dst, b) in shm.iter_mut().zip(pipe.buf.drain(..n)) {
                *dst = b;
            }
            n
        };
        // Nothing moved on a request for something: wait (a read with no writer left is the
        // end of the file instead).
        if n == 0 && !r.is_empty() && (write || pipe.writers > 0) {
            let client = ipc::badge_client(badge);
            let events = if write {
                abi::poll::WRITE
            } else {
                abi::poll::READ
            };
            self.armed.retain(|&(c, j, _)| !(c == client && j == i));
            self.armed.push((client, i, events));
            return Reply::Now(Response::err(Status::Pending));
        }
        Reply::Now(Response::ok(n as u64))
    }

    /// The table index of handle `h`, if it belongs to `client`.
    fn handle(&self, client: u64, h: u64) -> Result<usize, Status> {
        let i = (h as usize).checked_sub(1).ok_or(Status::BadHandle)?;
        match self.opens.get(i) {
            Some(Some(o)) if o.client == client => Ok(i),
            _ => Err(Status::BadHandle),
        }
    }

    fn opened(&self, i: usize) -> &Open {
        self.opens[i].as_ref().unwrap()
    }

    /// Fills `out` with directory records from the handle's position; returns the bytes used.
    fn read_dir(&mut self, i: usize, out: &mut [u8]) -> Result<usize, Error> {
        let (m, ino, mut pos) = (self.opened(i).mount, self.opened(i).ino, self.opened(i).pos);
        let fs = self.vfs(m)?;
        let mut used = 0;
        while let Some((e, next)) = fs.readdir(ino, pos)? {
            let name = e.name.as_bytes();
            let len = (api::DIRENT_HEADER + name.len() + 7) & !7;
            if used + len > out.len() {
                break;
            }
            let st = fs.stat(e.ino)?;
            let r = &mut out[used..used + len];
            r[0..8].copy_from_slice(&st.size.to_le_bytes());
            r[8..12].copy_from_slice(&st.mtime.to_le_bytes());
            r[12] = kind_code(st.kind);
            r[13] = name.len() as u8;
            r[14..16].copy_from_slice(&st.perm.to_le_bytes());
            r[16..18].copy_from_slice(&(st.uid as u16).to_le_bytes());
            r[18..20].copy_from_slice(&(st.gid as u16).to_le_bytes());
            r[20..24].copy_from_slice(&e.ino.to_le_bytes());
            r[24..24 + name.len()].copy_from_slice(name);
            used += len;
            pos = next;
        }
        self.opens[i].as_mut().unwrap().pos = pos;
        Ok(used)
    }

    fn request_inner(&mut self, badge: u64, req: Request) -> Result<u64, Status> {
        let client = ipc::badge_client(badge);
        let (off, len) = (req.offset as usize, req.len as usize);
        let shm = server::shm(badge);
        let now = self.now();
        let c = self.cred(badge);
        match req.op {
            Op::Open => {
                let p = path_at(shm, off, len)?;
                self.open(&c, client, &p, req.handle).map_err(perm_status)
            }
            Op::Close => {
                let i = self.handle(client, req.handle)?;
                self.close(i);
                Ok(0)
            }
            Op::Read => {
                let i = self.handle(client, req.handle)?;
                let r = region(off, len)?;
                if self.opened(i).dir {
                    return self
                        .read_dir(i, &mut shm[r])
                        .map(|n| n as u64)
                        .map_err(to_status);
                }
                let (m, ino, pos) = (self.opened(i).mount, self.opened(i).ino, self.opened(i).pos);
                let n = self
                    .vfs(m)
                    .and_then(|fs| fs.read(ino, pos, &mut shm[r]))
                    .map_err(to_status)?;
                self.opens[i].as_mut().unwrap().pos += n as u64;
                Ok(n as u64)
            }
            Op::Write => {
                let i = self.handle(client, req.handle)?;
                let r = region(off, len)?;
                let o = self.opened(i);
                let (m, ino, mut pos, append) = (o.mount, o.ino, o.pos, o.append);
                if !o.write {
                    return Err(Status::NotPermitted);
                }
                if append {
                    pos = self
                        .vfs(m)
                        .and_then(|fs| fs.stat(ino))
                        .map_err(to_status)?
                        .size;
                    self.opens[i].as_mut().unwrap().pos = pos;
                }
                let n = self
                    .vfs(m)
                    .and_then(|fs| fs.write(ino, pos, &shm[r], now))
                    .map_err(to_status)?;
                self.opens[i].as_mut().unwrap().pos += n as u64;
                Ok(n as u64)
            }
            Op::Stat => {
                let i = self.handle(client, req.handle)?;
                if let Some(p) = self.opened(i).pipe {
                    let size = self.pipes[p].as_ref().map_or(0, |p| p.buf.len() as u64);
                    let at = region(off, core::mem::size_of::<abi::FileStat>())?.start;
                    put(
                        shm,
                        at,
                        &abi::FileStat {
                            size,
                            ..Default::default()
                        },
                    );
                    return Ok(0);
                }
                let (m, ino) = (self.opened(i).mount, self.opened(i).ino);
                let st = self.vfs(m).and_then(|fs| fs.stat(ino)).map_err(to_status)?;
                let at = region(off, core::mem::size_of::<abi::FileStat>())?.start;
                put_stat(shm, at, &st, m);
                Ok(0)
            }
            Op::Control => self.control(&c, client, req, shm, now),
        }
    }

    fn control(
        &mut self,
        c: &Cred,
        client: u64,
        req: Request,
        shm: &mut [u8],
        now: u32,
    ) -> Result<u64, Status> {
        let (off, len) = (req.offset as usize, req.len as usize);
        match req.handle {
            abi::poll::ARM => {
                let i = self.handle(client, req.len)?;
                let ready = self.ready(i) & (req.offset | abi::poll::HUP);
                self.armed.retain(|&(c, j, _)| !(c == client && j == i));
                if ready == 0 {
                    self.armed.push((client, i, req.offset));
                }
                Ok(ready)
            }
            api::NOTIFY_DELAY => {
                let ms = |us: u64| (us / 1000).min(u32::MAX as u64);
                Ok(ms(self.notify_delay.0) << 32 | ms(self.notify_delay.1))
            }
            api::PIPE_STATE => {
                let i = self.handle(client, req.len)?;
                let p = self.opened(i).pipe.ok_or(Status::BadRequest)?;
                let pipe = self.pipes[p].as_ref().ok_or(Status::NotFound)?;
                let on = |j: usize| self.opens[j].as_ref().is_some_and(|o| o.pipe == Some(p));
                let armed = self.armed.iter().filter(|&&(_, j, _)| on(j)).count();
                let mine = self
                    .armed
                    .iter()
                    .filter(|&&(c, j, _)| c == client && j == i)
                    .count();
                let opens = (0..self.opens.len()).filter(|&j| on(j)).count();
                let writer = (0..self.opens.len())
                    .find(|&j| on(j) && self.opened(j).write)
                    .map_or(255, |j| self.opened(j).client & 0xff);
                let b = |v: usize| v.min(255) as u64;
                Ok(pipe.buf.len().min(0xffff) as u64
                    | b(pipe.readers as usize) << 16
                    | b(pipe.writers as usize) << 24
                    | b(armed) << 32
                    | b(mine) << 40
                    | b(opens) << 48
                    | writer << 56)
            }
            api::PIPE => {
                let p = match self.pipes.iter().position(Option::is_none) {
                    Some(p) => p,
                    None => {
                        self.pipes.push(None);
                        self.pipes.len() - 1
                    }
                };
                self.pipes[p] = Some(Pipe {
                    // Grows as data comes: most pipes never hold PIPE_SIZE bytes.
                    buf: VecDeque::new(),
                    readers: 1,
                    writers: 1,
                });
                let end = |write| Open {
                    client,
                    uid: c.uid,
                    mount: Mount::Tmp,
                    ino: 0,
                    pos: 0,
                    write,
                    append: false,
                    dir: false,
                    pipe: Some(p),
                };
                let read = self.add_open(end(false), c.daemon);
                let write = read.and_then(|_| self.add_open(end(true), c.daemon));
                match (read, write) {
                    (Ok(r), Ok(w)) => {
                        shm[0..8].copy_from_slice(&r.to_le_bytes());
                        shm[8..16].copy_from_slice(&w.to_le_bytes());
                        Ok(0)
                    }
                    (r, _) => {
                        if let Ok(r) = r {
                            self.close(r as usize - 1);
                        }
                        self.pipes[p] = None;
                        Err(Status::NoSpace)
                    }
                }
            }
            api::SHARE => {
                let i = self.handle(client, req.len)?;
                self.may_take(client, c.uid, c.daemon)?;
                // Whoever redeems it gets the handle without a permission check: unguessable,
                // from devices' generator, and single use.
                let token = libos::Handle::from_slot(abi::CAP_DEVICES)
                    .control(abi::devices::RANDOM, 0)
                    .map_err(|_| Status::WouldBlock)?
                    | 1;
                let open = self.opened(i).clone();
                if let Some(p) = open.pipe
                    && let Some(pipe) = self.pipes[p].as_mut()
                {
                    // The token keeps the end open until it is redeemed or dropped.
                    if open.write {
                        pipe.writers += 1;
                    } else {
                        pipe.readers += 1;
                    }
                }
                self.shared.push(Shared {
                    token,
                    issuer: client,
                    open,
                });
                Ok(token)
            }
            api::REDEEM => {
                let k = self
                    .shared
                    .iter()
                    .position(|s| s.token == req.offset)
                    .ok_or(Status::NotFound)?;
                let mut open = self.shared.swap_remove(k).open;
                (open.client, open.uid) = (client, c.uid);
                match self.add_open(open.clone(), c.daemon) {
                    Ok(h) => Ok(h),
                    Err(e) => {
                        if let Some(p) = open.pipe {
                            self.release_end(p, open.write);
                        }
                        Err(e)
                    }
                }
            }
            api::DROP_TOKEN => {
                if let Some(k) = self.shared.iter().position(|s| s.token == req.offset) {
                    let open = self.shared.swap_remove(k).open;
                    if let Some(p) = open.pipe {
                        self.release_end(p, open.write);
                    }
                }
                Ok(0)
            }
            api::SEEK => {
                let i = self.handle(client, req.len)?;
                if self.opened(i).pipe.is_some() {
                    return Err(Status::BadRequest);
                }
                self.opens[i].as_mut().unwrap().pos = req.offset;
                Ok(req.offset)
            }
            api::TRUNCATE => {
                let i = self.handle(client, req.len)?;
                let o = self.opened(i);
                let (m, ino) = (o.mount, o.ino);
                if !o.write || o.pipe.is_some() || o.dir {
                    return Err(Status::NotPermitted);
                }
                self.vfs(m)
                    .and_then(|fs| fs.truncate(ino, req.offset, now))
                    .map(|()| 0)
                    .map_err(to_status)
            }
            api::SET_TIMES => {
                let i = self.handle(client, req.len)?;
                let o = self.opened(i);
                let (m, ino, write) = (o.mount, o.ino, o.write);
                if o.pipe.is_some() {
                    return Err(Status::BadRequest);
                }
                let st = self.vfs(m).and_then(|fs| fs.stat(ino)).map_err(to_status)?;
                if !write && c.uid != 0 && c.uid != st.uid {
                    return Err(Status::NotPermitted);
                }
                let word = |k: usize| u64::from_le_bytes(shm[k * 8..k * 8 + 8].try_into().unwrap());
                let time = |s: u64, ns: u64| (s.min(u32::MAX as u64) as u32, ns as u32);
                let atime = (req.offset & api::TIMES_ACCESS != 0).then(|| time(word(0), word(1)));
                let mtime = (req.offset & api::TIMES_MODIFY != 0).then(|| time(word(2), word(3)));
                self.vfs(m)
                    .and_then(|fs| fs.set_times(ino, atime, mtime))
                    .map(|()| 0)
                    .map_err(to_status)
            }
            api::SET_APPEND => {
                let i = self.handle(client, req.len)?;
                if self.opened(i).pipe.is_some() {
                    return Err(Status::BadRequest);
                }
                self.opens[i].as_mut().unwrap().append = req.offset & api::open::APPEND != 0;
                Ok(0)
            }
            api::SYNC => self.sync().map(|()| 0).map_err(to_status),
            api::SLOT_READ | api::SLOT_WRITE => {
                let s = self.slots.as_ref().ok_or(Status::NotFound)?;
                if c.uid != 0 {
                    return Err(Status::NotPermitted);
                }
                // Never the running slot: only the other one, and the state.
                let other = 1 - s.running as usize;
                let which = req.offset >> 56;
                let part = match which {
                    api::SLOT_STATE => s.state,
                    api::SLOT_BOOT => s.boot[other],
                    api::SLOT_SYS => s.sys[other],
                    _ => None,
                }
                .ok_or(Status::NotFound)?;
                let at = req.offset & ((1 << 56) - 1);
                let r = region(0, len)?;
                let block = cache::BLOCK as u64;
                if !at.is_multiple_of(block) || !(len as u64).is_multiple_of(block) {
                    return Err(Status::BadRequest);
                }
                if at + len as u64 > part.1 {
                    return Err(Status::TooLarge);
                }
                // The data partition whole on the disk first, its counts included (`Ext2::sync`;
                // `raw` alone would write the cache's blocks without them).
                self.sync().map_err(to_status)?;
                let cache = self.cache.as_ref().ok_or(Status::NotFound)?;
                let write = req.handle == api::SLOT_WRITE;
                cache
                    .borrow_mut()
                    .raw(write, part.0 + at, &mut shm[r], which == api::SLOT_STATE)
                    .map_err(|_| Status::BadRequest)?;
                Ok(len as u64)
            }
            api::CRASH if self.selftest => panic!("crash requested (test build)"),
            api::BLK_CRASH if self.selftest => {
                disk::page().crash.store(1, Ordering::Relaxed);
                Ok(0)
            }
            api::MKDIR | api::RMDIR | api::UNLINK => {
                let p = path_at(shm, off, len)?;
                let removing = req.handle != api::MKDIR;
                let (m, dir, name) = self
                    .parent_for_change(c, &p, removing)
                    .map_err(perm_status)?;
                let owner = Owner {
                    uid: c.uid,
                    gid: c.gid,
                    perm: 0o755,
                };
                match req.handle {
                    api::MKDIR => self
                        .vfs(m)
                        .and_then(|fs| fs.mkdir(dir, &name, owner, now))
                        .map(drop),
                    api::RMDIR => self.vfs(m).and_then(|fs| fs.rmdir(dir, &name, now)),
                    _ => self.remove_file(m, dir, &name, now),
                }
                .map(|()| 0)
                .map_err(to_status)
            }
            api::CHMOD | api::CHOWN => {
                let p = path_at(shm, 0, len)?;
                let (m, ino) = self.resolve(c, &p).map_err(perm_status)?;
                let st = self.vfs(m).and_then(|v| v.stat(ino)).map_err(to_status)?;
                let (perm, owner) = if req.handle == api::CHMOD {
                    // The owner of a file, or root, may change its permissions.
                    if c.uid != 0 && c.uid != st.uid {
                        return Err(Status::NotPermitted);
                    }
                    (Some(req.offset as u16), None)
                } else {
                    // Only root gives files away.
                    if c.uid != 0 {
                        return Err(Status::NotPermitted);
                    }
                    let (uid, gid) = (req.offset as u32, (req.offset >> 32) as u32);
                    let keep = |v: u32, old: u32| if v == u32::MAX { old } else { v };
                    (None, Some((keep(uid, st.uid), keep(gid, st.gid))))
                };
                if p.starts_with("/etc/") {
                    self.users.stale = true;
                }
                self.vfs(m)
                    .and_then(|v| v.set_attr(ino, perm, owner))
                    .map(|()| 0)
                    .map_err(to_status)
            }
            api::RENAME => {
                let both = path_at(shm, off, len)?;
                let (from, to) = both.split_once('\0').ok_or(Status::BadRequest)?;
                let (m1, d1, n1) = self.parent_for_change(c, from, true).map_err(perm_status)?;
                let (m2, d2, n2) = self.parent_for_change(c, to, false).map_err(perm_status)?;
                if m1 != m2 {
                    return Err(Status::NotPermitted); // no moves between file systems
                }
                // A file (or symbolic link, ADR-41) replaced while open is kept for its
                // handles, as `rm` keeps it.
                let replaced = self.vfs(m1).and_then(|fs| fs.lookup(d2, &n2));
                if let Ok(old) = replaced
                    && self.is_open(m1, old)
                    && self
                        .vfs(m1)
                        .and_then(|fs| fs.stat(old))
                        .is_ok_and(|s| s.kind != Kind::Dir)
                {
                    self.remove_file(m1, d2, &n2, now).map_err(to_status)?;
                }
                let fs = self.vfs(m1).map_err(to_status)?;
                fs.rename(d1, &n1, d2, &n2, now)
                    .map(|()| 0)
                    .map_err(to_status)
            }
            api::SYMLINK => {
                let both = path_at(shm, off, len)?;
                let (target, path) = both.split_once('\0').ok_or(Status::BadRequest)?;
                if target.is_empty() || target.len() > ext2::SYMLINK_MAX || target.contains('\0') {
                    return Err(Status::BadRequest);
                }
                let (m, dir, name) = self
                    .parent_for_change(c, path, false)
                    .map_err(perm_status)?;
                let owner = Owner {
                    uid: c.uid,
                    gid: c.gid,
                    perm: 0o777,
                };
                self.vfs(m)
                    .and_then(|fs| fs.symlink(dir, &name, target, owner, now))
                    .map(|_| 0)
                    .map_err(to_status)
            }
            api::LINK => {
                let both = path_at(shm, off, len)?;
                let (from, to) = both.split_once('\0').ok_or(Status::BadRequest)?;
                let (m1, ino) = self.resolve(c, from).map_err(perm_status)?;
                let st = self
                    .vfs(m1)
                    .and_then(|fs| fs.stat(ino))
                    .map_err(to_status)?;
                // As Linux (EPERM): a directory has one name; and only its owner, or a user who
                // may read and write a plain file, names a file again (`protected_hardlinks`:
                // a second name must not keep someone else's file past its removal).
                let plain = st.kind == Kind::File && st.perm & 0o6000 == 0;
                if st.kind == Kind::Dir
                    || !(c.uid == 0 || c.uid == st.uid || plain && allowed(c, &st, READ | WRITE))
                {
                    return Err(Status::NotPermitted);
                }
                let (m2, dir, name) = self.parent_for_change(c, to, false).map_err(perm_status)?;
                if m1 != m2 {
                    return Err(Status::NotPermitted); // no links between file systems
                }
                self.vfs(m1)
                    .and_then(|fs| fs.link(dir, &name, ino, now))
                    .map(|()| 0)
                    .map_err(to_status)
            }
            api::READLINK => {
                let p = path_at(shm, off, len)?;
                let (m, ino) = self.resolve(c, &p).map_err(perm_status)?;
                let target = self
                    .vfs(m)
                    .and_then(|fs| fs.readlink(ino))
                    .map_err(to_status)?;
                let r = region(0, target.len())?;
                shm[r].copy_from_slice(target.as_bytes());
                Ok(target.len() as u64)
            }
            api::STATFS => {
                let (total, free) = self.disk.as_ref().map_or((0, 0), Vfs::statfs);
                put(shm, 0, &abi::FsStat { total, free });
                Ok(0)
            }
            api::STAT_PATH => {
                let p = path_at(shm, off, len)?;
                let (m, ino) = self.resolve(c, &p).map_err(perm_status)?;
                let st = self.vfs(m).and_then(|fs| fs.stat(ino)).map_err(to_status)?;
                put_stat(shm, 0, &st, m);
                Ok(0)
            }
            _ => Err(Status::BadRequest),
        }
    }

    fn sync(&mut self) -> Result<(), Error> {
        self.alarm_set = false;
        match self.disk.as_mut() {
            Some(d) => Vfs::sync(d),
            None => Ok(()),
        }
    }

    /// After every request and signal: write back within a second of the first change, and
    /// handle signals that arrived while waiting for the disk.
    fn after(&mut self) {
        // handling them waits for the disk too (`drain_log`, `close_ended`, `sync`),
        // which stashes newer signals; left there, a "client ended" waited for the next request.
        while self.after_once() {}
    }

    /// One pass of `after`; whether signals (the timer's too) were stashed meanwhile.
    fn after_once(&mut self) -> bool {
        let Some(shared) = self.cache.clone() else {
            return false;
        };
        let (timer, other, dirty, crowded) = {
            let mut cache = shared.borrow_mut();
            (
                core::mem::take(&mut cache.timer_pending),
                core::mem::take(&mut cache.other_signals),
                cache.dirty_count != 0,
                // ADR-52: a transaction commits here, between requests, before the
                // cache has to make room by writing metadata in the middle of one.
                cache.meta_dirty() > cache.slots() / 4,
            )
        };
        if other & abi::NOTIFY_CLIENTS != 0 {
            self.close_ended();
        }
        if other & abi::NOTIFY_POWER != 0 {
            self.power_off();
        }
        if other & abi::NOTIFY_LOG != 0 {
            self.drain_log();
        }
        if (timer && self.alarm_set) || crowded {
            if let Err(e) = self.sync() {
                eprintln!("fs: write back failed: {e:?}");
            }
        } else if dirty && !self.alarm_set {
            let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
            self.alarm_set = devices.control(abi::devices::ALARM, 1_000_000).is_ok();
        }
        let cache = shared.borrow();
        cache.other_signals != 0 || cache.timer_pending
    }

    /// `init`'s new log records to the end of `/var/log/system.log`, as one write. At
    /// 1 MiB the file becomes `system.log.1`, replacing the previous one: two files at most.
    fn drain_log(&mut self) {
        const LOG: &str = "/var/log/system.log";
        const ROTATE_AT: u64 = 1 << 20;
        let ring = log_ring();
        let (tail, head) = (
            ring.tail.load(Ordering::Acquire),
            ring.head.load(Ordering::Acquire),
        );
        if head == tail || self.disk.is_none() {
            return;
        }
        let batch: Vec<u8> = (tail..head)
            .map(|i| ring.data[i as usize % abi::LOG_RING])
            .collect();
        ring.tail.store(head, Ordering::Release);
        let now = self.now();
        let owner = Owner {
            uid: 0,
            gid: ADMIN_GID,
            perm: 0o640,
        };
        let stored = (|| -> Result<(), Perm> {
            let (m, dir, name) = self.parent(&ROOT, LOG)?;
            let v = self.vfs(m)?;
            let mut ino = v.lookup(dir, &name).ok();
            if let Some(i) = ino
                && v.stat(i)?.size + batch.len() as u64 > ROTATE_AT
            {
                v.rename(dir, &name, dir, "system.log.1", now)?;
                ino = None;
            }
            let ino = match ino {
                Some(i) => i,
                None => v.create(dir, &name, owner, now)?,
            };
            let size = v.stat(ino)?.size;
            v.write(ino, size, &batch, now)?;
            Ok(())
        })();
        if let Err(e) = stored {
            eprintln!("fs: cannot write the system log: {e:?}");
        }
    }

    /// The power button: write everything back, then power off.
    fn power_off(&mut self) {
        if let Err(e) = self.sync() {
            eprintln!("fs: write back before power off failed: {e:?}");
        }
        let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
        let _ = devices.control(abi::devices::SHUTDOWN, 0);
    }

    /// Closes the handles of the clients `init` reported ended, forgets their waiting requests
    /// and the tokens they shared but nobody redeemed.
    fn close_ended(&mut self) {
        // init asks for the network service's image this way too (it never calls fs).
        if page().want_net.swap(0, Ordering::AcqRel) != 0 {
            send_image(self, "/sbin/net", abi::init::NET_IMAGE);
        }
        let mut ended = [0u64; 4];
        for (e, w) in ended.iter_mut().zip(&page().ended) {
            *e = w.swap(0, Ordering::AcqRel);
        }
        if ended.iter().any(|&e| e != 0) {
            let at = page().ended_at_us.load(Ordering::Relaxed);
            let d = (libos::now().as_micros() as u64).saturating_sub(at);
            self.notify_delay = (d, self.notify_delay.1.max(d));
        }
        let gone = |client: u64| ended[(client / 64) as usize % 4] & (1 << (client % 64)) != 0;
        for i in 0..self.opens.len() {
            if self.opens[i].as_ref().is_some_and(|o| gone(o.client)) {
                self.close(i);
            }
        }
        let mut k = 0;
        while k < self.shared.len() {
            if gone(self.shared[k].issuer) {
                let open = self.shared.swap_remove(k).open;
                match open.pipe {
                    Some(p) => self.release_end(p, open.write),
                    None => self.forget(open.mount, open.ino),
                }
            } else {
                k += 1;
            }
        }
        // Pipe ends closed with their owners: the other ends' pollers learn it.
        self.armed.retain(|&(c, _, _)| !gone(c));
        self.wake_armed();
    }
}

fn log_ring() -> &'static abi::LogRing {
    // SAFETY: init maps the LogRing at LOG before starting fs; head and tail are atomics, and fs
    // reads only the bytes before `head`.
    unsafe { &*(abi::LOG as *const abi::LogRing) }
}

fn page() -> &'static abi::FsPage {
    // SAFETY: init maps the FsPage at FS_PAGE before starting fs; its fields are atomics.
    unsafe { &*(abi::FS_PAGE as *const abi::FsPage) }
}

fn put<T>(shm: &mut [u8], at: usize, v: &T) {
    let n = core::mem::size_of::<T>();
    // SAFETY: `T` is plain repr(C) data; callers keep `at + n` inside the session region.
    let bytes = unsafe { core::slice::from_raw_parts(v as *const T as *const u8, n) };
    shm[at..at + n].copy_from_slice(bytes);
}

fn put_stat(shm: &mut [u8], at: usize, st: &vfs::Stat, m: Mount) {
    put(
        shm,
        at,
        &abi::FileStat {
            size: st.size,
            mtime: st.mtime as u64,
            kind: kind_code(st.kind),
            perm: st.perm,
            uid: st.uid,
            gid: st.gid,
            mtime_ns: st.mtime_ns,
            atime: st.atime as u64,
            atime_ns: st.atime_ns,
            ino: st.ino as u64,
            dev: match m {
                Mount::Disk => 1,
                Mount::Tmp => 2,
                Mount::Sys => 3,
            },
            links: st.links as u32,
        },
    );
}

impl Handler for Fs {
    fn request(&mut self, _ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let client = ipc::badge_client(badge);
        let pipe = match req.op {
            Op::Read | Op::Write => self
                .handle(client, req.handle)
                .ok()
                .filter(|&i| self.opened(i).pipe.is_some()),
            _ => None,
        };
        let reply = match pipe {
            Some(i) => self.pipe_io(badge, i, req),
            None => Reply::Now(match self.request_inner(badge, req) {
                Ok(v) => Response::ok(v),
                Err(s) => Response::err(s),
            }),
        };
        self.after();
        self.wake_armed();
        reply
    }

    fn notified(&mut self, _ctx: &mut Ctx, bits: u64) {
        if bits & abi::NOTIFY_CLIENTS != 0 {
            self.close_ended();
        }
        if bits & abi::NOTIFY_POWER != 0 {
            self.power_off();
        }
        if bits & abi::NOTIFY_LOG != 0 {
            self.drain_log();
        }
        if bits & abi::NOTIFY_TIMER != 0
            && let Some(cache) = self.cache.as_ref()
        {
            cache.borrow_mut().timer_pending = true;
        }
        self.after();
    }
}

/// Gives `devices` the random seed kept on the disk, then stores a fresh one for the next boot
/// (`/var/lib/random-seed`, readable by root only).
fn refresh_seed(fs: &mut Fs) {
    const SEED: &str = "/var/lib/random-seed";
    let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
    let mut seed = [0u8; 32];
    if let Ok((m, ino)) = fs.resolve(&ROOT, SEED)
        && let Ok(v) = fs.vfs(m)
    {
        let n = v.read(ino, 0, &mut seed).unwrap_or(0);
        for chunk in seed[..n].chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            let _ = devices.control(abi::devices::ADD_ENTROPY, u64::from_le_bytes(word));
        }
    }
    for chunk in seed.chunks_mut(8) {
        match devices.control(abi::devices::RANDOM, 0) {
            Ok(v) => chunk.copy_from_slice(&v.to_le_bytes()),
            Err(_) => return,
        }
    }
    let owner = Owner {
        uid: 0,
        gid: 0,
        perm: 0o600,
    };
    let now = fs.now();
    let stored = (|| -> Result<(), Perm> {
        let ino = match fs.resolve(&ROOT, SEED) {
            Ok((_, ino)) => ino,
            Err(_) => {
                let (m, dir, name) = fs.parent(&ROOT, SEED)?;
                fs.vfs(m)?.create(dir, &name, owner, now)?
            }
        };
        let v = fs.vfs(Mount::Disk)?;
        v.write(ino, 0, &seed, now)?;
        Ok(())
    })();
    if let Err(e) = stored {
        eprintln!("fs: cannot store the random seed: {e:?}");
    }
}

/// Reads `/bin/login` into an `EXEC` buffer and hands it to `init`, which starts the login
/// screen from it (programs live on the disk, it; `init` never calls `fs`).
fn send_shell(fs: &mut Fs) {
    send_image(fs, "/bin/login", abi::init::LEADER_IMAGE);
    // ADR-46: the service manager, which init starts and supervises.
    send_image(fs, "/sbin/svcmgr", abi::init::SVCMGR_IMAGE);
}

/// Reads the program at `path` into an `EXEC` buffer and hands it to `init` with `code`
/// (`LEADER_IMAGE`, `NET_IMAGE`); `init` checks it is the image built with the system.
fn send_image(fs: &mut Fs, path: &str, code: u64) {
    let result = (|| -> Result<(), String> {
        let (m, ino) = fs
            .resolve(&ROOT, path)
            .map_err(|e| alloc::format!("{e:?}"))?;
        let v = fs.vfs(m).map_err(|e| alloc::format!("{e:?}"))?;
        let size = v.stat(ino).map_err(|e| alloc::format!("{e:?}"))?.size as usize;
        let init = libos::Handle::from_slot(abi::CAP_INIT);
        init.control(abi::init::EXEC_BUFFER, size as u64)
            .map_err(|e| alloc::format!("EXEC buffer: {e:?}"))?;
        // SAFETY: init mapped `size` bytes at `exec_at` for fs.
        let buf = unsafe { core::slice::from_raw_parts_mut(abi::exec_at(size) as *mut u8, size) };
        let got = v.read(ino, 0, buf).map_err(|e| alloc::format!("{e:?}"))?;
        if got != size {
            return Err("short read".into());
        }
        init.call(Op::Control, code, size as u64, 0)
            .map(drop)
            .map_err(|e| alloc::format!("{e:?}"))
    })();
    if let Err(e) = result {
        eprintln!("fs: cannot hand {path} to init: {e}");
    }
}

/// `/etc/services`, if there is one, goes to `init`'s service manager; earlier
/// (ADR-42): `/etc/aot-keys` goes to `init` too, the keys it trusts to sign compiled modules.
fn send_services(fs: &mut Fs) {
    send_etc(fs, "/etc/services", abi::init::SERVICES);
    send_etc(fs, "/etc/aot-keys", abi::init::AOT_KEYS);
}

fn send_etc(fs: &mut Fs, path: &str, op: u64) {
    let Ok((m, ino)) = fs.resolve(&ROOT, path) else {
        return;
    };
    // What init trusts must be root's alone: owned by root, writable by no one else.
    match fs.vfs(m).and_then(|v| v.stat(ino)) {
        Ok(st) if st.uid == 0 && st.perm & 0o022 == 0 => {}
        _ => {
            eprintln!("fs: {path} is not root's alone (owner root, mode 644 or less); not used");
            return;
        }
    }
    // SAFETY: init maps SHM_INIT_SIZE bytes there for every process; fs is single-threaded.
    let shm =
        unsafe { core::slice::from_raw_parts_mut(abi::SHM_INIT as *mut u8, abi::SHM_INIT_SIZE) };
    let Ok(n) = fs.vfs(m).and_then(|v| v.read(ino, 0, shm)) else {
        return;
    };
    let init = libos::Handle::from_slot(abi::CAP_INIT);
    if init.call(Op::Control, op, 0, n as u64).is_err() {
        eprintln!("fs: init refused {path} (see its log)");
    }
}

/// A disk read or write through DMA pages at `at`, before the cache is in use.
fn raw(disk: &mut Disk, write: bool, lba: u64, len: usize, at: usize) -> Result<(), disk::Error> {
    let pages: Vec<usize> = (0..len.div_ceil(nvme::PAGE))
        .map(|i| at + i * nvme::PAGE)
        .collect();
    disk.submit(write, lba, len, &pages)?;
    // No client can have handles or pending writes yet: other signals are irrelevant here.
    wait_disk(disk).0
}

/// A partition: (first byte, length in bytes).
type Part = (u64, u64);

/// The partitions `fs` mounts.
enum Layout {
    /// One ext2/ext3 partition of the Linux type at `/` (disks made).
    Single(Part),
    /// ADR-62: the data partition at `/`, and the running system slot (after it on
    /// the disk) for `/bin`, `/sbin` and `/usr`.
    Slots { data: Part, slots: Slots },
}

/// ADR-64: the A/B disk's other partitions, and the slot running (the slots'
/// state says which: `slots::State::running`).
struct Slots {
    state: Option<Part>,
    boot: [Option<Part>; 2],
    sys: [Option<Part>; 2],
    running: u8,
}

/// The partitions from the GPT.
fn find_partitions(disk: &mut Disk) -> Result<Option<Layout>, disk::Error> {
    let bs = disk.block_size as u64;
    let buf = nvme::RESERVED;
    raw(disk, false, 1, bs as usize, buf)?;
    let header = dma(buf, 92);
    if &header[0..8] != b"EFI PART" {
        return Ok(None);
    }
    let word = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let half = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let entries_lba = word(header, 72);
    let count = half(header, 80).min(128) as usize;
    let size = half(header, 84) as usize;
    if size < 128 || size * count > 32 << 10 {
        return Ok(None);
    }
    raw(
        disk,
        false,
        entries_lba,
        (size * count).next_multiple_of(bs as usize),
        buf,
    )?;
    let table = dma(buf, size * count);
    let find = |kind: &[u8; 16]| {
        table.chunks(size).find(|e| e[0..16] == *kind).map(|e| {
            let (first, last) = (word(e, 32), word(e, 40));
            (first * bs, (last + 1 - first) * bs)
        })
    };
    let sys = [find(&abi::disk::SYS_A), find(&abi::disk::SYS_B)];
    let (boot, state) = (
        [find(&abi::disk::BOOT_A), find(&abi::disk::BOOT_B)],
        find(&abi::disk::STATE),
    );
    let single = find(&LINUX_FS).map(Layout::Single);
    let Some(data) = find(&abi::disk::DATA) else {
        return Ok(single);
    };
    if sys[0].is_none() || sys.iter().flatten().any(|s| s.0 < data.0 + data.1) {
        return Ok(single);
    }
    let mut running = 0;
    if let Some((first, len)) = state
        && len >= 2 * slots::COPY as u64
    {
        raw(disk, false, first / bs, 2 * slots::COPY, buf)?;
        let st = slots::State::load(dma(buf, 2 * slots::COPY));
        running = st.running();
        if sys[running as usize].is_none() {
            eprintln!(
                "fs: the slots' state says slot {}, which has no system partition",
                slots::name(running)
            );
            running = 0;
        }
    }
    let slots = Slots {
        state,
        boot,
        sys,
        running,
    };
    Ok(Some(Layout::Slots { data, slots }))
}

/// NVMe self-test (`--selftest`): read speed (at least 50 MB/s) with many 64 KiB
/// commands in flight, and a write read back in the free sectors before the first partition.
fn selftest(disk: &mut Disk) -> Result<(), disk::Error> {
    let bs = disk.block_size as u64;
    let slots = (cache::dma_len() - nvme::RESERVED) / nvme::MAX_IO;
    let len = (16usize << 20).min((disk.blocks * bs) as usize);
    let start = libos::now();
    let mut off = 0;
    while off < len {
        for s in 0..slots.min((len - off) / nvme::MAX_IO) {
            let at = nvme::RESERVED + s * nvme::MAX_IO;
            let pages: Vec<usize> = (0..nvme::MAX_IO / nvme::PAGE)
                .map(|i| at + i * nvme::PAGE)
                .collect();
            if disk.in_flight().count_ones() as usize >= nvme::QUEUE - 1 {
                wait_disk(disk).0?;
            }
            disk.submit(false, off as u64 / bs, nvme::MAX_IO, &pages)?;
            off += nvme::MAX_IO;
        }
        wait_disk(disk).0?;
    }
    let us = (libos::now() - start).as_micros().max(1) as usize;
    println!("METRIC nvme_read_mbps={}", len / us);
    let lba = (512 << 10) / bs;
    let (a, b) = (nvme::RESERVED, nvme::RESERVED + nvme::PAGE);
    raw(disk, false, lba, nvme::PAGE, a)?;
    let saved: Vec<u8> = dma(a, nvme::PAGE).to_vec();
    for (i, x) in dma(b, nvme::PAGE).iter_mut().enumerate() {
        *x = (i * 7) as u8;
    }
    raw(disk, true, lba, nvme::PAGE, b)?;
    raw(disk, false, lba, nvme::PAGE, a)?;
    let ok = dma(a, nvme::PAGE)
        .iter()
        .enumerate()
        .all(|(i, &x)| x == (i * 7) as u8);
    dma(b, nvme::PAGE).copy_from_slice(&saved);
    raw(disk, true, lba, nvme::PAGE, b)?;
    if !ok {
        eprintln!("fs: NVME SELFTEST: FAIL (read back differs)");
        return Err(disk::Error::BadRequest);
    }
    println!("fs: NVME SELFTEST: PASS ({} MB/s)", len / us);
    Ok(())
}

fn main(args: libos::Args) -> i64 {
    // The disk region's size: init's (smaller on headless builds).
    cache::DMA_LEN.store(
        disk::page().dma_len.load(Ordering::Acquire) as usize,
        Ordering::Relaxed,
    );
    let mut disk = Disk::new();
    println!(
        "fs: disk {} ({} MiB, {} B blocks) through blk",
        disk.model(),
        (disk.blocks * disk.block_size as u64) >> 20,
        disk.block_size
    );
    if args.iter().any(|a| a == "--selftest")
        && let Err(e) = selftest(&mut disk)
    {
        eprintln!("fs: NVME SELFTEST: FAIL ({e:?})");
    }
    let layout = find_partitions(&mut disk).unwrap_or_else(|e| {
        eprintln!("fs: cannot read the partition table: {e:?}");
        None
    });
    let (disk, sys, cache, slots) =
        match layout {
            None => {
                eprintln!("fs: no ext2 partition: only /tmp is available");
                (None, None, None, None)
            }
            Some(layout) => {
                let ((start, len), slots) = match layout {
                    Layout::Single(part) => (part, None),
                    Layout::Slots { data, slots } => (data, Some(slots)),
                };
                let sys = slots.as_ref().and_then(|s| s.sys[s.running as usize]);
                // One cache for the disk from the data partition's start (its journal's numbering)
                // through the system slots.
                let span = slots
                    .as_ref()
                    .and_then(|s| s.sys.iter().flatten().map(|(s, l)| s + l).max())
                    .map_or(len, |end| end - start);
                let cache: cache::Shared = alloc::rc::Rc::new(core::cell::RefCell::new(
                    Cache::new(disk, start, span, DEFAULT_CACHE_KIB * 1024 / cache::BLOCK),
                ));
                let blocks = |bytes: u64| bytes / cache::BLOCK as u64;
                let data = ext2::Ext2::mount(View::new(cache.clone(), 0, blocks(len), true))
                    .inspect_err(|e| eprintln!("fs: cannot mount the data partition: {e:?}"))
                    .ok();
                let sys = sys.and_then(|(s, l)| {
                    let view = View::new(cache.clone(), blocks(s - start), blocks(l), false);
                    ext2::Ext2::mount(view)
                        .inspect_err(|e| eprintln!("fs: cannot mount the system slot: {e:?}"))
                        .ok()
                        .map(vfs::ReadOnly)
                });
                (data, sys, Some(cache), slots)
            }
        };
    let mut fs = Fs {
        disk,
        sys,
        cache,
        slots,
        tmp: RamFs::new(TMP_LIMIT),
        opens: (0..MAX_OPEN).map(|_| None).collect(),
        orphans: Vec::new(),
        pipes: Vec::new(),
        armed: Vec::new(),
        shared: Vec::new(),
        users: Users::default(),
        wall: Cell::new((libos::now().as_secs(), libos::wall_clock().unwrap_or(0))),
        alarm_set: false,
        notify_delay: (0, 0),
        selftest: args.iter().any(|a| a == "--selftest"),
    };
    // /etc/fs: `cache_kib=<n>` sets the block cache size (at most what the DMA region holds).
    fs.load_users();
    let root = Cred {
        uid: 0,
        gid: 0,
        groups: Vec::new(),
        daemon: true,
    };
    if let Ok((m, ino)) = fs.resolve(&root, "/etc/fs") {
        let mut buf = [0u8; 256];
        let n = fs
            .vfs(m)
            .and_then(|v| v.read(ino, 0, &mut buf))
            .unwrap_or(0);
        let text = core::str::from_utf8(&buf[..n]).unwrap_or("");
        if let Some(kib) = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("cache_kib="))
            .and_then(|v| v.trim().parse::<usize>().ok())
            && let Some(cache) = fs.cache.as_ref()
        {
            cache.borrow_mut().set_slots(kib * 1024 / cache::BLOCK);
        }
        if let Some(kib) = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("tmp_kib="))
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            fs.tmp.set_limit(kib.min(TMP_MAX_KIB) * 1024);
        }
    }
    refresh_seed(&mut fs);
    fs.drain_log();
    send_services(&mut fs);
    send_image(&mut fs, "/sbin/net", abi::init::NET_IMAGE);
    send_shell(&mut fs);
    if let Some(d) = fs.disk.as_mut() {
        let (total, free) = Vfs::statfs(d);
        let cache = d.blocks_mut().cache.borrow();
        let cache_kib = cache.slots() * cache::BLOCK / 1024;
        let kind = if cache.journaled() { "ext3" } else { "ext2" };
        println!(
            "fs: / is {kind} ({} MiB, {} MiB free), cache {cache_kib} KiB; /tmp in RAM ({} KiB)",
            total >> 20,
            free >> 20,
            fs.tmp.limit() >> 10
        );
    }
    if let (Some(sys), Some(slots)) = (fs.sys.as_ref(), fs.slots.as_ref()) {
        let (total, free) = Vfs::statfs(sys);
        println!(
            "fs: /bin, /sbin, /usr from system slot {} (ext2, read-only, {} MiB, {} MiB free)",
            slots::name(slots.running),
            total >> 20,
            free >> 20
        );
    }
    server::run_passive(&mut fs)
}
