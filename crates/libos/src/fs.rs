//! Files, directories and pipes: handles to `fs` (docs/ipc/fs.md). Relative
//! paths are taken from the current directory (`libos::cwd`). Data goes through the session
//! region shared with `fs`, 64 KiB per call.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{Error, Handle, Result};
use abi::fs as api;

fn server() -> Handle {
    Handle::from_slot(abi::CAP_FS)
}

pub(crate) fn shm() -> &'static mut [u8] {
    // SAFETY: init maps SHM_FS_SIZE bytes there for every program; programs are single-threaded.
    unsafe { core::slice::from_raw_parts_mut(abi::SHM_FS as *mut u8, abi::SHM_FS_SIZE) }
}

/// Puts `path`, made absolute, at the start of the session region; its length.
fn put(path: &str) -> Result<u64> {
    put_raw(&crate::absolute(path))
}

fn put_raw(text: &str) -> Result<u64> {
    let shm = shm();
    if text.len() > shm.len() {
        return Err(Error::TooLarge);
    }
    shm[..text.len()].copy_from_slice(text.as_bytes());
    Ok(text.len() as u64)
}

fn path_op(code: u64, path: &str) -> Result<()> {
    let len = put(path)?;
    server().call(ipc::Op::Control, code, 0, len).map(drop)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// ADR-41: kept and read, never followed by `fs`.
    Symlink,
    Other,
}

fn kind(code: u8) -> Kind {
    match code {
        api::KIND_FILE => Kind::File,
        api::KIND_DIR => Kind::Dir,
        api::KIND_SYMLINK => Kind::Symlink,
        _ => Kind::Other,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Metadata {
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: u64,
    pub kind: Kind,
    /// Permission bits (`0o755`), owner and group.
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
    /// nanoseconds of `mtime`; the access time (seconds, nanoseconds).
    pub mtime_ns: u32,
    pub atime: u64,
    pub atime_ns: u32,
    /// The file's number, and its file system (1 the disk, 2 `/tmp`).
    pub ino: u64,
    pub dev: u32,
    /// ADR-41: its names (hard links).
    pub links: u32,
}

impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }
}

fn read_stat() -> Metadata {
    // SAFETY: fs wrote a FileStat at the start of the region; plain data, read unaligned.
    let st = unsafe { (abi::SHM_FS as *const abi::FileStat).read_unaligned() };
    Metadata {
        size: st.size,
        mtime: st.mtime,
        kind: kind(st.kind),
        perm: st.perm,
        uid: st.uid,
        gid: st.gid,
        mtime_ns: st.mtime_ns,
        atime: st.atime,
        atime_ns: st.atime_ns,
        ino: st.ino,
        dev: st.dev,
        links: st.links,
    }
}

/// An open file or directory; closed when dropped.
pub struct File {
    handle: u64,
}

impl File {
    fn open_with(path: &str, flags: u64) -> Result<File> {
        let len = put(path)?;
        let handle = server().call(ipc::Op::Open, flags, 0, len)?;
        Ok(File { handle })
    }

    /// Opens with `abi::fs::open` flags (`WRITE`, `CREATE`, `TRUNCATE`, `APPEND`,
    /// `EXCLUSIVE`, `LINK`; none: read). For servers of other protocols (SFTP).
    pub fn open_flags(path: &str, flags: u64) -> Result<File> {
        File::open_with(path, flags)
    }

    /// Opens for reading (a directory too: `read_dir` uses this).
    pub fn open(path: &str) -> Result<File> {
        File::open_with(path, 0)
    }

    /// Opens for writing; created if missing, emptied if it exists.
    pub fn create(path: &str) -> Result<File> {
        File::open_with(
            path,
            api::open::WRITE | api::open::CREATE | api::open::TRUNCATE,
        )
    }

    /// Opens for writing at the end; created if missing.
    pub fn append(path: &str) -> Result<File> {
        File::open_with(
            path,
            api::open::WRITE | api::open::CREATE | api::open::APPEND,
        )
    }

    /// Reads up to `buf.len()` bytes from the current position; 0 at the end (of a pipe: when
    /// every writer closed it).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        read_handle(self.handle, buf)
    }

    /// For `crate::poll`.
    pub fn source(&self) -> crate::Source {
        crate::Source::Fs(self.handle)
    }

    /// The handle number, to pass to a started program (`Stdio::Handle`).
    pub fn handle(&self) -> u64 {
        self.handle
    }

    pub fn read_to_end(&mut self, out: &mut Vec<u8>) -> Result<usize> {
        let start = out.len();
        loop {
            let n = server().call(ipc::Op::Read, self.handle, 0, abi::SHM_FS_SIZE as u64)? as usize;
            if n == 0 {
                return Ok(out.len() - start);
            }
            out.try_reserve(n).map_err(|_| Error::NoMemory)?;
            out.extend_from_slice(&shm()[..n]);
        }
    }

    /// Writes all of `data`; to a pipe, blocks while it is full. `Err(Closed)`: a pipe whose
    /// readers all closed it.
    pub fn write_all(&mut self, data: &[u8]) -> Result<()> {
        write_handle(self.handle, data)
    }

    pub fn seek(&mut self, pos: u64) -> Result<()> {
        server()
            .call(ipc::Op::Control, api::SEEK, pos, self.handle)
            .map(drop)
    }

    pub fn metadata(&self) -> Result<Metadata> {
        server().call(ipc::Op::Stat, self.handle, 0, 0)?;
        Ok(read_stat())
    }

    /// Sets the file's size (open for writing): cut, or grown with zeros. The position stays.
    pub fn set_len(&mut self, size: u64) -> Result<()> {
        server()
            .call(ipc::Op::Control, api::TRUNCATE, size, self.handle)
            .map(drop)
    }

    /// ADR-52: the file, and everything else `fs` has cached, on the disk when this
    /// returns (one journal transaction for the metadata, after the data).
    pub fn sync_all(&self) -> Result<()> {
        sync()
    }

    /// Sets the access and/or modification time, as (seconds, nanoseconds) since the Unix
    /// epoch: through a handle open for writing, or as the file's owner or root.
    pub fn set_times(
        &mut self,
        atime: Option<(u64, u32)>,
        mtime: Option<(u64, u32)>,
    ) -> Result<()> {
        let mut which = 0;
        let mut words = [0u64; 4];
        if let Some((s, ns)) = atime {
            which |= api::TIMES_ACCESS;
            (words[0], words[1]) = (s, ns as u64);
        }
        if let Some((s, ns)) = mtime {
            which |= api::TIMES_MODIFY;
            (words[2], words[3]) = (s, ns as u64);
        }
        let shm = shm();
        for (i, w) in words.iter().enumerate() {
            shm[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        server()
            .call(ipc::Op::Control, api::SET_TIMES, which, self.handle)
            .map(drop)
    }

    /// Whether every write goes to the end of the file (as opened with `APPEND`).
    pub fn set_append(&mut self, append: bool) -> Result<()> {
        let flag = if append { api::open::APPEND } else { 0 };
        server()
            .call(ipc::Op::Control, api::SET_APPEND, flag, self.handle)
            .map(drop)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = server().call(ipc::Op::Close, self.handle, 0, 0);
    }
}

/// `poll::ARM` on handle `h`.
pub(crate) fn arm(h: u64, events: u64) -> Result<u64> {
    server().call(ipc::Op::Control, abi::poll::ARM, events, h)
}

pub(crate) fn read_handle(handle: u64, buf: &mut [u8]) -> Result<usize> {
    let len = buf.len().min(abi::SHM_FS_SIZE);
    let n = server().call(ipc::Op::Read, handle, 0, len as u64)? as usize;
    buf[..n].copy_from_slice(&shm()[..n]);
    Ok(n)
}

/// Writes the first `len` bytes of the session region (already there) to `handle`.
pub(crate) fn write_region(handle: u64, len: usize) -> Result<()> {
    let mut at = 0;
    while at < len {
        let n = server().call(ipc::Op::Write, handle, at as u64, (len - at) as u64)? as usize;
        if n == 0 {
            return Err(Error::NoSpace);
        }
        at += n;
    }
    Ok(())
}

pub(crate) fn write_handle(handle: u64, data: &[u8]) -> Result<()> {
    for chunk in data.chunks(abi::SHM_FS_SIZE) {
        shm()[..chunk.len()].copy_from_slice(chunk);
        write_region(handle, chunk.len())?;
    }
    Ok(())
}

/// A pipe: (read end, write end). Its buffer holds `abi::fs::PIPE_SIZE` bytes.
pub fn pipe() -> Result<(File, File)> {
    server().control(api::PIPE, 0)?;
    let shm = shm();
    let read = u64::from_le_bytes(shm[0..8].try_into().unwrap());
    let write = u64::from_le_bytes(shm[8..16].try_into().unwrap());
    Ok((File { handle: read }, File { handle: write }))
}

/// A single-use token giving another process its own handle to what `handle` refers to (public
/// for `grab`, an earlier test of `fs`'s share of tokens).
pub fn share(handle: u64) -> Result<u64> {
    server().call(ipc::Op::Control, api::SHARE, 0, handle)
}

pub(crate) fn redeem(token: u64) -> Result<u64> {
    server().control(api::REDEEM, token)
}

pub(crate) fn drop_token(token: u64) -> Result<()> {
    server().control(api::DROP_TOKEN, token).map(drop)
}

pub fn read(path: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    File::open(path)?.read_to_end(&mut out)?;
    Ok(out)
}

pub fn read_to_string(path: &str) -> Result<String> {
    String::from_utf8(read(path)?).map_err(|_| Error::BadRequest)
}

/// Replaces the file's contents with `data` (creating it).
pub fn write(path: &str, data: &[u8]) -> Result<()> {
    File::create(path)?.write_all(data)
}

/// What is at `path`, a symbolic link itself included (`fs` follows none, ADR-41).
pub fn metadata(path: &str) -> Result<Metadata> {
    path_op(api::STAT_PATH, path)?;
    Ok(read_stat())
}

/// One directory entry.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    pub mtime: u64,
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
    /// its number in its file system.
    pub ino: u64,
}

/// The entries of a directory, `.` and `..` included, in on-disk order.
pub fn read_dir(path: &str) -> Result<Vec<DirEntry>> {
    let dir = File::open(path)?;
    if !dir.metadata()?.is_dir() {
        return Err(Error::NotDir);
    }
    let mut out = Vec::new();
    loop {
        let n = server().call(ipc::Op::Read, dir.handle, 0, abi::SHM_FS_SIZE as u64)? as usize;
        if n == 0 {
            return Ok(out);
        }
        let shm = shm();
        let mut at = 0;
        while at + api::DIRENT_HEADER <= n {
            let r = &shm[at..n];
            let name_len = r[13] as usize;
            let h = api::DIRENT_HEADER;
            let name = String::from_utf8_lossy(&r[h..h + name_len]).into_owned();
            let u16_at = |i: usize| u16::from_le_bytes([r[i], r[i + 1]]);
            out.push(DirEntry {
                size: u64::from_le_bytes(r[0..8].try_into().unwrap()),
                mtime: u32::from_le_bytes(r[8..12].try_into().unwrap()) as u64,
                kind: kind(r[12]),
                perm: u16_at(14),
                uid: u16_at(16) as u32,
                gid: u16_at(18) as u32,
                ino: u32::from_le_bytes(r[20..24].try_into().unwrap()) as u64,
                name,
            });
            at += (api::DIRENT_HEADER + name_len + 7) & !7;
        }
    }
}

pub fn create_dir(path: &str) -> Result<()> {
    path_op(api::MKDIR, path)
}

pub fn remove_dir(path: &str) -> Result<()> {
    path_op(api::RMDIR, path)
}

pub fn remove_file(path: &str) -> Result<()> {
    path_op(api::UNLINK, path)
}

pub fn rename(from: &str, to: &str) -> Result<()> {
    let (from, to) = (crate::absolute(from), crate::absolute(to));
    let len = put_raw(&alloc::format!("{from}\0{to}"))?;
    server()
        .call(ipc::Op::Control, api::RENAME, 0, len)
        .map(drop)
}

/// ADR-41: a symbolic link at `path` holding `target` (not followed by `fs`).
pub fn symlink(target: &str, path: &str) -> Result<()> {
    let len = put_raw(&alloc::format!("{target}\0{}", crate::absolute(path)))?;
    server()
        .call(ipc::Op::Control, api::SYMLINK, 0, len)
        .map(drop)
}

/// ADR-41: a second name `to` for the file (or symbolic link) at `from`.
pub fn hard_link(from: &str, to: &str) -> Result<()> {
    let (from, to) = (crate::absolute(from), crate::absolute(to));
    let len = put_raw(&alloc::format!("{from}\0{to}"))?;
    server().call(ipc::Op::Control, api::LINK, 0, len).map(drop)
}

/// ADR-41: the target of the symbolic link at `path` (`BadRequest` if it is not one).
pub fn read_link(path: &str) -> Result<String> {
    let len = put(path)?;
    let n = server().call(ipc::Op::Control, api::READLINK, 0, len)? as usize;
    let bytes = shm().get(..n).ok_or(Error::BadRequest)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| Error::BadRequest)
}

/// Changes a file's permission bits (its owner or root only).
pub fn chmod(path: &str, perm: u16) -> Result<()> {
    let len = put(path)?;
    server()
        .call(ipc::Op::Control, api::CHMOD, perm as u64, len)
        .map(drop)
}

/// Gives a file to user `uid` and group `gid` (`u32::MAX` keeps one). Root only.
pub fn chown(path: &str, uid: u32, gid: u32) -> Result<()> {
    let len = put(path)?;
    let ids = uid as u64 | (gid as u64) << 32;
    server()
        .call(ipc::Op::Control, api::CHOWN, ids, len)
        .map(drop)
}

/// Writes everything `fs` has cached back to the disk.
pub fn sync() -> Result<()> {
    server().control(api::SYNC, 0).map(drop)
}

/// ADR-64, root only: reads `buf` (whole 4 KiB blocks, at most 64 KiB) from
/// `which` (`abi::fs::SLOT_*`: the slots' state, or the slot not running) at byte `at`.
pub fn slot_read(which: u64, at: u64, buf: &mut [u8]) -> Result<()> {
    server().call(
        ipc::Op::Control,
        api::SLOT_READ,
        which << 56 | at,
        buf.len() as u64,
    )?;
    buf.copy_from_slice(&shm()[..buf.len()]);
    Ok(())
}

/// Writes `data` (as `slot_read`). The running slot is never written.
pub fn slot_write(which: u64, at: u64, data: &[u8]) -> Result<()> {
    shm()
        .get_mut(..data.len())
        .ok_or(Error::TooLarge)?
        .copy_from_slice(data);
    server()
        .call(
            ipc::Op::Control,
            api::SLOT_WRITE,
            which << 56 | at,
            data.len() as u64,
        )
        .map(drop)
}

/// The slots' state (`slots`), root only.
pub fn slot_state() -> Result<slots::State> {
    let mut both = alloc::vec![0u8; 2 * slots::COPY];
    slot_read(api::SLOT_STATE, 0, &mut both)?;
    Ok(slots::State::load(&both))
}

/// Writes `st` as the slots' state (its next copy: a power cut leaves the last one).
pub fn store_slot_state(st: &mut slots::State) -> Result<()> {
    let (at, copy) = st.store();
    slot_write(api::SLOT_STATE, at as u64, &copy)
}

/// Size and free space of the disk's file system, in bytes.
pub fn statfs() -> Result<abi::FsStat> {
    server().control(api::STATFS, 0)?;
    // SAFETY: fs wrote an FsStat at the start of the region.
    Ok(unsafe { (abi::SHM_FS as *const abi::FsStat).read_unaligned() })
}
