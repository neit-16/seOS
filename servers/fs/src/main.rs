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
mod vfs;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use abi::fs as api;
use libos::{eprintln, println};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status, Token};

use cache::{Cache, dma, wait_disk};
use vfs::{Error, Kind, RamFs, Vfs};

libos::entry!(main);

/// Most open handles, all clients together.
const MAX_OPEN: usize = 256;
/// Default cache size: 2 MiB, changed by `cache_kib=` in /etc/fs.
const DEFAULT_CACHE_KIB: usize = 2048;
const TMP_LIMIT: usize = 512 << 10;
/// GPT partition type "Linux file system data", in GPT byte order.
const LINUX_FS: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mount {
    Disk,
    Tmp,
}

#[derive(Clone)]
struct Open {
    client: u64,
    mount: Mount,
    ino: u32,
    pos: u64,
    write: bool,
    dir: bool,
    /// A pipe end: the pipe, and whether this is its write end (`write` says the same).
    pipe: Option<usize>,
}

/// A request waiting on a pipe: its reply, client badge, and session region range.
struct Waiting {
    token: Token,
    badge: u64,
    off: usize,
    len: usize,
}

struct Pipe {
    buf: VecDeque<u8>,
    /// Open read and write ends, shared tokens included.
    readers: u32,
    writers: u32,
    reader: Option<Waiting>,
    writer: Option<Waiting>,
}

/// A handle shared through a token (`SHARE`), waiting to be redeemed by another process.
struct Shared {
    token: u64,
    issuer: u64,
    open: Open,
}

struct Fs {
    disk: Option<ext2::Ext2<Cache>>,
    tmp: RamFs,
    opens: Vec<Option<Open>>,
    pipes: Vec<Option<Pipe>>,
    shared: Vec<Shared>,
    next_token: u64,
    boot_wall: u64,
    alarm_set: bool,
    /// Started with `--selftest` (test builds): `CRASH` is accepted.
    selftest: bool,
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
    }
}

fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::File => api::KIND_FILE,
        Kind::Dir => api::KIND_DIR,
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
    fn now(&self) -> u32 {
        (self.boot_wall + libos::now().as_secs()) as u32
    }

    fn vfs(&mut self, m: Mount) -> Result<&mut dyn Vfs, Error> {
        match m {
            Mount::Disk => self
                .disk
                .as_mut()
                .map(|d| d as &mut dyn Vfs)
                .ok_or(Error::NotFound),
            Mount::Tmp => Ok(&mut self.tmp),
        }
    }

    /// The mount and the components below it of `path` (normalized, taken from `/`).
    fn split(path: &str) -> (Mount, Vec<String>) {
        let norm = cmdline::absolute("/", path);
        let parts: Vec<String> = norm
            .split('/')
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect();
        if parts.first().is_some_and(|p| p == "tmp") {
            (Mount::Tmp, parts[1..].to_vec())
        } else {
            (Mount::Disk, parts)
        }
    }

    fn walk(&mut self, m: Mount, parts: &[String]) -> Result<u32, Error> {
        let fs = self.vfs(m)?;
        let mut ino = fs.root();
        for p in parts {
            ino = fs.lookup(ino, p)?;
        }
        Ok(ino)
    }

    fn resolve(&mut self, path: &str) -> Result<(Mount, u32), Error> {
        let (m, parts) = Self::split(path);
        Ok((m, self.walk(m, &parts)?))
    }

    /// The directory holding the last component of `path`, and that name. A mount's root has
    /// no parent here (`Exists`: it cannot be created, removed or renamed).
    fn parent(&mut self, path: &str) -> Result<(Mount, u32, String), Error> {
        let (m, mut parts) = Self::split(path);
        let name = parts.pop().ok_or(Error::Exists)?;
        if m == Mount::Disk && parts.is_empty() && name == "tmp" {
            return Err(Error::Exists);
        }
        Ok((m, self.walk(m, &parts)?, name))
    }

    fn open(&mut self, client: u64, path: &str, flags: u64) -> Result<u64, Error> {
        let now = self.now();
        let write = flags & api::open::WRITE != 0;
        let create = flags & api::open::CREATE != 0;
        let (m, ino) = match self.resolve(path) {
            Ok(_) if create && flags & api::open::EXCLUSIVE != 0 => return Err(Error::Exists),
            Ok(found) => found,
            Err(Error::NotFound) if create => {
                let (m, dir, name) = self.parent(path)?;
                (m, self.vfs(m)?.create(dir, &name, now)?)
            }
            Err(e) => return Err(e),
        };
        let st = self.vfs(m)?.stat(ino)?;
        let dir = st.kind == Kind::Dir;
        if dir && write {
            return Err(Error::IsDir);
        }
        if write && flags & api::open::TRUNCATE != 0 && st.size != 0 {
            self.vfs(m)?.truncate(ino, now)?;
        }
        let pos = if flags & api::open::APPEND != 0 {
            st.size
        } else {
            0
        };
        let slot = self
            .opens
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoSpace)?;
        self.opens[slot] = Some(Open {
            client,
            mount: m,
            ino,
            pos,
            write,
            dir,
            pipe: None,
        });
        Ok(slot as u64 + 1)
    }

    /// A free handle slot for `open`; its handle number.
    fn add_open(&mut self, open: Open) -> Result<u64, Status> {
        let slot = self
            .opens
            .iter()
            .position(Option::is_none)
            .ok_or(Status::NoSpace)?;
        self.opens[slot] = Some(open);
        Ok(slot as u64 + 1)
    }

    /// Closes handle slot `i` (pipe ends wake whoever waits on the other end).
    fn close(&mut self, ctx: &mut Ctx, i: usize) {
        if let Some(open) = self.opens[i].take()
            && let Some(p) = open.pipe
        {
            self.release_end(ctx, p, open.write);
        }
    }

    /// One reference to a pipe end is gone (a closed handle or a dropped token).
    fn release_end(&mut self, ctx: &mut Ctx, p: usize, write: bool) {
        let Some(pipe) = self.pipes[p].as_mut() else {
            return;
        };
        if write {
            pipe.writers -= 1;
        } else {
            pipe.readers -= 1;
        }
        if pipe.writers == 0
            && pipe.buf.is_empty()
            && let Some(w) = pipe.reader.take()
        {
            ctx.respond(w.token, Response::ok(0)); // end of file
        }
        if pipe.readers == 0
            && let Some(w) = pipe.writer.take()
        {
            ctx.respond(w.token, Response::err(Status::Closed));
        }
        if pipe.readers == 0 && pipe.writers == 0 {
            self.pipes[p] = None;
        }
    }

    /// Moves bytes between a pipe and whoever waits on it.
    fn serve_pipe(&mut self, ctx: &mut Ctx, p: usize) {
        let Some(pipe) = self.pipes[p].as_mut() else {
            return;
        };
        if let Some(w) = pipe.reader.as_ref()
            && (!pipe.buf.is_empty() || pipe.writers == 0)
        {
            let n = w.len.min(pipe.buf.len());
            let shm = server::shm(w.badge);
            for (dst, b) in shm[w.off..w.off + n].iter_mut().zip(pipe.buf.drain(..n)) {
                *dst = b;
            }
            let w = pipe.reader.take().unwrap();
            ctx.respond(w.token, Response::ok(n as u64));
        }
        if let Some(w) = pipe.writer.as_ref() {
            let space = api::PIPE_SIZE - pipe.buf.len();
            if space > 0 {
                let n = w.len.min(space);
                pipe.buf.extend(&server::shm(w.badge)[w.off..w.off + n]);
                let w = pipe.writer.take().unwrap();
                ctx.respond(w.token, Response::ok(n as u64));
            }
        }
    }

    /// `read` and `write` on a pipe end: at once if there is data (or room), else later.
    fn pipe_io(&mut self, ctx: &mut Ctx, badge: u64, i: usize, req: Request) -> Reply {
        let open = self.opened(i);
        let (p, write) = (open.pipe.unwrap(), open.write);
        let (off, len) = (req.offset as usize, req.len as usize);
        let Ok(r) = region(off, len) else {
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
        let ready = if write {
            pipe.buf.len() < api::PIPE_SIZE || len == 0
        } else {
            !pipe.buf.is_empty() || pipe.writers == 0 || len == 0
        };
        let busy = if write {
            pipe.writer.is_some()
        } else {
            pipe.reader.is_some()
        };
        if !ready && busy {
            return Reply::Now(Response::err(Status::WouldBlock)); // one waiter per end
        }
        let Some(token) = ctx.defer() else {
            return Reply::Now(Response::err(Status::WouldBlock));
        };
        let w = Waiting {
            token,
            badge,
            off: r.start,
            len,
        };
        if write {
            pipe.writer = Some(w);
        } else {
            pipe.reader = Some(w);
        }
        // Serve at once if possible (also wakes the other end), else the request waits.
        self.serve_pipe(ctx, p);
        self.serve_pipe(ctx, p);
        Reply::Later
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
            r[14..16].fill(0);
            r[16..16 + name.len()].copy_from_slice(name);
            used += len;
            pos = next;
        }
        self.opens[i].as_mut().unwrap().pos = pos;
        Ok(used)
    }

    fn request_inner(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Result<u64, Status> {
        let client = ipc::badge_client(badge);
        let (off, len) = (req.offset as usize, req.len as usize);
        let shm = server::shm(badge);
        let now = self.now();
        match req.op {
            Op::Open => {
                let p = path_at(shm, off, len)?;
                self.open(client, &p, req.handle).map_err(to_status)
            }
            Op::Close => {
                let i = self.handle(client, req.handle)?;
                self.close(ctx, i);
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
                let (m, ino, pos) = (o.mount, o.ino, o.pos);
                if !o.write {
                    return Err(Status::NotPermitted);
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
                            mtime: 0,
                            kind: 0,
                        },
                    );
                    return Ok(0);
                }
                let (m, ino) = (self.opened(i).mount, self.opened(i).ino);
                let st = self.vfs(m).and_then(|fs| fs.stat(ino)).map_err(to_status)?;
                let at = region(off, core::mem::size_of::<abi::FileStat>())?.start;
                put_stat(shm, at, &st);
                Ok(0)
            }
            Op::Control => self.control(ctx, client, req, shm, now),
        }
    }

    fn control(
        &mut self,
        ctx: &mut Ctx,
        client: u64,
        req: Request,
        shm: &mut [u8],
        now: u32,
    ) -> Result<u64, Status> {
        let (off, len) = (req.offset as usize, req.len as usize);
        match req.handle {
            api::PIPE => {
                let p = match self.pipes.iter().position(Option::is_none) {
                    Some(p) => p,
                    None => {
                        self.pipes.push(None);
                        self.pipes.len() - 1
                    }
                };
                self.pipes[p] = Some(Pipe {
                    buf: VecDeque::with_capacity(api::PIPE_SIZE),
                    readers: 1,
                    writers: 1,
                    reader: None,
                    writer: None,
                });
                let end = |write| Open {
                    client,
                    mount: Mount::Tmp,
                    ino: 0,
                    pos: 0,
                    write,
                    dir: false,
                    pipe: Some(p),
                };
                let read = self.add_open(end(false));
                let write = read.and_then(|_| self.add_open(end(true)));
                match (read, write) {
                    (Ok(r), Ok(w)) => {
                        shm[0..8].copy_from_slice(&r.to_le_bytes());
                        shm[8..16].copy_from_slice(&w.to_le_bytes());
                        Ok(0)
                    }
                    (r, _) => {
                        if let Ok(r) = r {
                            self.close(ctx, r as usize - 1);
                        }
                        self.pipes[p] = None;
                        Err(Status::NoSpace)
                    }
                }
            }
            api::SHARE => {
                let i = self.handle(client, req.len)?;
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
                // Not guessable in practice (counter mixed with the clock); single use.
                self.next_token = self.next_token.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let token = (self.next_token ^ libos::now().as_nanos() as u64) | 1;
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
                open.client = client;
                match self.add_open(open.clone()) {
                    Ok(h) => Ok(h),
                    Err(e) => {
                        if let Some(p) = open.pipe {
                            self.release_end(ctx, p, open.write);
                        }
                        Err(e)
                    }
                }
            }
            api::DROP_TOKEN => {
                if let Some(k) = self.shared.iter().position(|s| s.token == req.offset) {
                    let open = self.shared.swap_remove(k).open;
                    if let Some(p) = open.pipe {
                        self.release_end(ctx, p, open.write);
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
                if !o.write || o.pipe.is_some() {
                    return Err(Status::NotPermitted);
                }
                self.vfs(m)
                    .and_then(|fs| fs.truncate(ino, now))
                    .map_err(to_status)?;
                self.opens[i].as_mut().unwrap().pos = 0;
                Ok(0)
            }
            api::SYNC => self.sync().map(|()| 0).map_err(to_status),
            api::CRASH if self.selftest => panic!("crash requested (test build)"),
            api::MKDIR | api::RMDIR | api::UNLINK => {
                let p = path_at(shm, off, len)?;
                let (m, dir, name) = self.parent(&p).map_err(to_status)?;
                let fs = self.vfs(m).map_err(to_status)?;
                match req.handle {
                    api::MKDIR => fs.mkdir(dir, &name, now).map(drop),
                    api::RMDIR => fs.rmdir(dir, &name, now),
                    _ => fs.unlink(dir, &name, now),
                }
                .map(|()| 0)
                .map_err(to_status)
            }
            api::RENAME => {
                let both = path_at(shm, off, len)?;
                let (from, to) = both.split_once('\0').ok_or(Status::BadRequest)?;
                let (m1, d1, n1) = self.parent(from).map_err(to_status)?;
                let (m2, d2, n2) = self.parent(to).map_err(to_status)?;
                if m1 != m2 {
                    return Err(Status::NotPermitted); // no moves between file systems
                }
                let fs = self.vfs(m1).map_err(to_status)?;
                fs.rename(d1, &n1, d2, &n2, now)
                    .map(|()| 0)
                    .map_err(to_status)
            }
            api::STATFS => {
                let (total, free) = self.disk.as_ref().map_or((0, 0), |d| d.statfs());
                put(shm, 0, &abi::FsStat { total, free });
                Ok(0)
            }
            api::STAT_PATH => {
                let p = path_at(shm, off, len)?;
                let (m, ino) = self.resolve(&p).map_err(to_status)?;
                let st = self.vfs(m).and_then(|fs| fs.stat(ino)).map_err(to_status)?;
                put_stat(shm, 0, &st);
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
    fn after(&mut self, ctx: &mut Ctx) {
        let Some(d) = self.disk.as_mut() else {
            return;
        };
        let cache = d.blocks_mut();
        let timer = core::mem::take(&mut cache.timer_pending);
        let other = core::mem::take(&mut cache.other_signals);
        let dirty = cache.dirty_count != 0;
        if other & abi::NOTIFY_CLIENTS != 0 {
            self.close_ended(ctx);
        }
        if other & abi::NOTIFY_POWER != 0 {
            self.power_off();
        }
        if timer && self.alarm_set {
            if let Err(e) = self.sync() {
                eprintln!("fs: write back failed: {e:?}");
            }
        } else if dirty && !self.alarm_set {
            let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
            self.alarm_set = devices.control(abi::devices::ALARM, 1_000_000).is_ok();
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
    fn close_ended(&mut self, ctx: &mut Ctx) {
        let mut ended = [0u64; 4];
        for (e, w) in ended.iter_mut().zip(&page().ended) {
            *e = w.swap(0, Ordering::AcqRel);
        }
        let gone = |client: u64| ended[(client / 64) as usize % 4] & (1 << (client % 64)) != 0;
        for pipe in self.pipes.iter_mut().flatten() {
            for w in [&mut pipe.reader, &mut pipe.writer] {
                if w.as_ref().is_some_and(|w| gone(ipc::badge_client(w.badge))) {
                    // Its reply cap died with it; this only frees the slot.
                    ctx.respond(w.take().unwrap().token, Response::err(Status::Closed));
                }
            }
        }
        for i in 0..self.opens.len() {
            if self.opens[i].as_ref().is_some_and(|o| gone(o.client)) {
                self.close(ctx, i);
            }
        }
        let mut k = 0;
        while k < self.shared.len() {
            if gone(self.shared[k].issuer) {
                let open = self.shared.swap_remove(k).open;
                if let Some(p) = open.pipe {
                    self.release_end(ctx, p, open.write);
                }
            } else {
                k += 1;
            }
        }
    }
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

fn put_stat(shm: &mut [u8], at: usize, st: &vfs::Stat) {
    put(
        shm,
        at,
        &abi::FileStat {
            size: st.size,
            mtime: st.mtime as u64,
            kind: kind_code(st.kind),
        },
    );
}

impl Handler for Fs {
    fn request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let current = &page().current;
        current.store(ipc::badge_client(badge) + 1, Ordering::Release);
        let client = ipc::badge_client(badge);
        let pipe = match req.op {
            Op::Read | Op::Write => self
                .handle(client, req.handle)
                .ok()
                .filter(|&i| self.opened(i).pipe.is_some()),
            _ => None,
        };
        let reply = match pipe {
            Some(i) => self.pipe_io(ctx, badge, i, req),
            None => Reply::Now(match self.request_inner(ctx, badge, req) {
                Ok(v) => Response::ok(v),
                Err(s) => Response::err(s),
            }),
        };
        self.after(ctx);
        current.store(0, Ordering::Release);
        reply
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        if bits & abi::NOTIFY_CLIENTS != 0 {
            self.close_ended(ctx);
        }
        if bits & abi::NOTIFY_POWER != 0 {
            self.power_off();
        }
        if bits & abi::NOTIFY_TIMER != 0
            && let Some(d) = self.disk.as_mut()
        {
            d.blocks_mut().timer_pending = true;
        }
        self.after(ctx);
    }
}

/// Reads `/bin/shell` into an `EXEC` buffer and hands it to `init`, which starts the shell from
/// it (programs live on the disk, it; `init` never calls `fs`).
fn send_shell(fs: &mut Fs) {
    let result = (|| -> Result<(), String> {
        let (m, ino) = fs
            .resolve("/bin/shell")
            .map_err(|e| alloc::format!("{e:?}"))?;
        let v = fs.vfs(m).map_err(|e| alloc::format!("{e:?}"))?;
        let size = v.stat(ino).map_err(|e| alloc::format!("{e:?}"))?.size as usize;
        let init = libos::Handle::from_slot(abi::CAP_INIT);
        init.control(abi::init::EXEC_BUFFER, size as u64)
            .map_err(|e| alloc::format!("EXEC buffer: {e:?}"))?;
        // SAFETY: init mapped `size` bytes at EXEC for fs.
        let buf = unsafe { core::slice::from_raw_parts_mut(abi::EXEC as *mut u8, size) };
        let got = v.read(ino, 0, buf).map_err(|e| alloc::format!("{e:?}"))?;
        if got != size {
            return Err("short read".into());
        }
        init.call(Op::Control, abi::init::SHELL_IMAGE, size as u64, 0)
            .map(drop)
            .map_err(|e| alloc::format!("{e:?}"))
    })();
    if let Err(e) = result {
        eprintln!("fs: cannot hand /bin/shell to init: {e}");
    }
}

/// A disk read or write through DMA pages at `at`, before the cache is in use.
fn raw(
    disk: &mut nvme::Nvme,
    write: bool,
    lba: u64,
    len: usize,
    at: usize,
) -> Result<(), nvme::Error> {
    let pages: Vec<usize> = (0..len.div_ceil(nvme::PAGE))
        .map(|i| at + i * nvme::PAGE)
        .collect();
    disk.submit(write, lba, len, &pages)?;
    // No client can have handles or pending writes yet: other signals are irrelevant here.
    wait_disk(disk).0
}

/// The ext2 partition from the GPT: (first byte, length in bytes).
fn find_partition(disk: &mut nvme::Nvme) -> Result<Option<(u64, u64)>, nvme::Error> {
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
    Ok(table.chunks(size).find(|e| e[0..16] == LINUX_FS).map(|e| {
        let (first, last) = (word(e, 32), word(e, 40));
        (first * bs, (last + 1 - first) * bs)
    }))
}

/// NVMe self-test (`--selftest`): read speed (at least 50 MB/s) with many 64 KiB
/// commands in flight, and a write read back in the free sectors before the first partition.
fn selftest(disk: &mut nvme::Nvme) -> Result<(), nvme::Error> {
    let bs = disk.block_size as u64;
    let slots = (abi::DMA_SIZE - nvme::RESERVED) / nvme::MAX_IO;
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
        return Err(nvme::Error::BadRequest);
    }
    println!("fs: NVME SELFTEST: PASS ({} MB/s)", len / us);
    Ok(())
}

fn start_disk() -> Result<nvme::Nvme, String> {
    let mut list = [abi::PciInfo::default(); 32];
    let n = libos::pci_devices(&mut list).unwrap_or(0);
    let dev = list[..n]
        .iter()
        .find(|d| d.class >> 8 == 0x0108)
        .ok_or_else(|| String::from("no NVMe controller on the PCIe bus"))?;
    let regs = libos::map_pci(dev.bdf, 0).map_err(|e| alloc::format!("BAR 0: {e:?}"))?;
    let dma_pa = libos::dma_alloc(abi::DMA_SIZE).map_err(|e| alloc::format!("DMA: {e:?}"))?;
    libos::pci_irq(dev.irq).map_err(|e| alloc::format!("IRQ: {e:?}"))?;
    // SAFETY: init mapped BAR 0 at `regs` and the DMA region at abi::DMA for this process.
    unsafe { nvme::Nvme::new(regs, abi::DMA, dma_pa) }.map_err(|e| alloc::format!("{e:?}"))
}

fn main(args: libos::Args) -> i64 {
    let mut disk = match start_disk() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fs: no disk: {e}");
            return 1;
        }
    };
    println!(
        "fs: NVMe {} ({} MiB, {} B blocks)",
        disk.model(),
        (disk.blocks * disk.block_size as u64) >> 20,
        disk.block_size
    );
    if args.iter().any(|a| a == "--selftest")
        && let Err(e) = selftest(&mut disk)
    {
        eprintln!("fs: NVME SELFTEST: FAIL ({e:?})");
    }
    let part = find_partition(&mut disk).unwrap_or_else(|e| {
        eprintln!("fs: cannot read the partition table: {e:?}");
        None
    });
    let disk = match part {
        None => {
            eprintln!("fs: no ext2 partition: only /tmp is available");
            None
        }
        Some((start, len)) => {
            let cache = Cache::new(disk, start, len, DEFAULT_CACHE_KIB * 1024 / cache::BLOCK);
            ext2::Ext2::mount(cache)
                .inspect_err(|e| eprintln!("fs: cannot mount the system partition: {e:?}"))
                .ok()
        }
    };
    let mut fs = Fs {
        disk,
        tmp: RamFs::new(TMP_LIMIT),
        opens: (0..MAX_OPEN).map(|_| None).collect(),
        pipes: Vec::new(),
        shared: Vec::new(),
        next_token: libos::now().as_nanos() as u64,
        boot_wall: libos::wall_clock().unwrap_or(0),
        alarm_set: false,
        selftest: args.iter().any(|a| a == "--selftest"),
    };
    // /etc/fs: `cache_kib=<n>` sets the block cache size (at most what the DMA region holds).
    if let Ok((m, ino)) = fs.resolve("/etc/fs") {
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
            && let Some(d) = fs.disk.as_mut()
        {
            d.blocks_mut().set_slots(kib * 1024 / cache::BLOCK);
        }
    }
    send_shell(&mut fs);
    if let Some(d) = fs.disk.as_mut() {
        let (total, free) = Vfs::statfs(d);
        let cache_kib = d.blocks_mut().slots() * cache::BLOCK / 1024;
        println!(
            "fs: / is ext2 ({} MiB, {} MiB free), cache {cache_kib} KiB; /tmp in RAM",
            total >> 20,
            free >> 20
        );
    }
    server::run(&mut fs)
}
