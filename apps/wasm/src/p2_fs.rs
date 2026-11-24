//! `wasi:filesystem` for components (ADR-43). A descriptor is a descriptor of
//! Preview 1's table (`files::Files`): the directories given, paths resolved inside them
//! (`Files::resolve`: no way above a directory descriptor, links followed inside it), the limit
//! of 64, and the path operations themselves are Preview 1's code.

use alloc::string::String;
use alloc::vec::Vec;

use wasmtime::component::Resource;

use crate::files::{self, Entry};
use crate::p2::wasi::clocks::wall_clock::Datetime;
use crate::p2::wasi::filesystem::{preopens, types as t};
use crate::p2::{Input, IoError, Output, State};
use crate::wasi::EBADF;

/// Preview 1's sync `fdflags`, which `descriptor-flags` also has.
const SYNCS: u16 = files::FD_SYNC | files::FD_DSYNC | files::FD_RSYNC;
const SYNC_FLAGS: [(t::DescriptorFlags, u16); 3] = [
    (t::DescriptorFlags::FILE_INTEGRITY_SYNC, files::FD_SYNC),
    (t::DescriptorFlags::DATA_INTEGRITY_SYNC, files::FD_DSYNC),
    (t::DescriptorFlags::REQUESTED_WRITE_SYNC, files::FD_RSYNC),
];

/// `wasi:filesystem/types.descriptor`: a descriptor of `Files`.
pub struct Descriptor(pub u32);

/// `wasi:filesystem/types.directory-entry-stream`: a directory read at once.
pub struct DirEntries(alloc::vec::IntoIter<t::DirectoryEntry>);

/// `error-code`, or a trap.
pub enum FsError {
    Code(t::ErrorCode),
    Trap(wasmtime::Error),
}

impl From<wasmtime::Error> for FsError {
    fn from(e: wasmtime::Error) -> FsError {
        FsError::Trap(e)
    }
}

impl From<wasmtime::component::ResourceTableError> for FsError {
    fn from(e: wasmtime::component::ResourceTableError) -> FsError {
        FsError::Trap(wasmtime::Error::new(e))
    }
}

/// A WASI errno (Preview 1's) as an `error-code`.
pub fn code(errno: i32) -> FsError {
    use t::ErrorCode as C;
    FsError::Code(match errno {
        files::EACCES => C::Access,
        files::EAGAIN => C::WouldBlock,
        EBADF => C::BadDescriptor,
        files::EEXIST => C::Exist,
        files::EFBIG => C::FileTooLarge,
        crate::wasi::EINVAL => C::Invalid,
        files::EISDIR => C::IsDirectory,
        files::ELOOP => C::Loop,
        files::ENAMETOOLONG => C::NameTooLong,
        files::ENOENT => C::NoEntry,
        files::ENOMEM | files::EMFILE => C::InsufficientMemory,
        files::ENOSPC => C::InsufficientSpace,
        files::ENOTDIR => C::NotDirectory,
        files::ENOTEMPTY => C::NotEmpty,
        files::ENOTSUP | crate::wasi::ENOSYS => C::Unsupported,
        files::ESPIPE => C::InvalidSeek,
        files::ENOTCAPABLE => C::NotPermitted,
        _ => C::Io,
    })
}

fn datetime(s: u64, ns: u32) -> Option<Datetime> {
    Some(Datetime {
        seconds: s,
        nanoseconds: ns,
    })
}

fn kind(k: libos::fs::Kind) -> t::DescriptorType {
    match k {
        libos::fs::Kind::Dir => t::DescriptorType::Directory,
        libos::fs::Kind::File => t::DescriptorType::RegularFile,
        libos::fs::Kind::Symlink => t::DescriptorType::SymbolicLink,
        libos::fs::Kind::Other => t::DescriptorType::Unknown,
    }
}

fn stat(m: &libos::fs::Metadata) -> t::DescriptorStat {
    t::DescriptorStat {
        type_: kind(m.kind),
        link_count: m.links.max(1) as u64,
        size: m.size,
        data_access_timestamp: datetime(m.atime, m.atime_ns),
        data_modification_timestamp: datetime(m.mtime, m.mtime_ns),
        status_change_timestamp: datetime(m.mtime, m.mtime_ns),
    }
}

/// The times to set, as Preview 1's `Times`.
fn times(s: &mut State, a: t::NewTimestamp, m: t::NewTimestamp) -> files::Times {
    let ns = crate::wasi::realtime_ns(&mut s.wasi);
    let now = (ns / 1_000_000_000, (ns % 1_000_000_000) as u32);
    let pick = |n| match n {
        t::NewTimestamp::NoChange => None,
        t::NewTimestamp::Now => Some(now),
        t::NewTimestamp::Timestamp(d) => Some((d.seconds, d.nanoseconds)),
    };
    (pick(a), pick(m))
}

/// A hash of what identifies a file (its device and inode), as `metadata-hash` asks.
fn hash(m: &libos::fs::Metadata) -> t::MetadataHashValue {
    // FNV-1a over the device and inode: equal for the same object, the only promise.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in (m.dev as u64)
        .to_le_bytes()
        .iter()
        .chain(&m.ino.to_le_bytes())
    {
        h = (h ^ *b as u64).wrapping_mul(0x100_0000_01b3);
    }
    t::MetadataHashValue {
        lower: h,
        upper: m.ino,
    }
}

impl State {
    fn fd(&mut self, d: &Resource<Descriptor>) -> Result<u32, FsError> {
        Ok(self.table.get(d)?.0)
    }

    /// `path` below descriptor `d` (`Files::resolve`).
    fn at(
        &mut self,
        d: &Resource<Descriptor>,
        path: &str,
        follow: bool,
    ) -> Result<files::Resolved, FsError> {
        let fd = self.fd(d)?;
        self.wasi.files.resolve(fd, path, follow).map_err(code)
    }

    /// What descriptor `d` is in the system: a directory's path, or the open file.
    fn meta(&mut self, d: &Resource<Descriptor>) -> Result<libos::fs::Metadata, FsError> {
        let fd = self.fd(d)?;
        let files = &mut self.wasi.files;
        match files.get(fd) {
            Some(Entry::File { file, .. }) => file.metadata().map_err(|e| code(files::errno(e))),
            Some(Entry::Dir { root, rel, .. }) => {
                let (root, rel) = (*root, rel.clone());
                libos::fs::metadata(&files.host(root, &rel)).map_err(|e| code(files::errno(e)))
            }
            _ => Err(code(EBADF)),
        }
    }

    /// Reads up to `len` bytes of file descriptor `fd` at `pos`: the bytes (empty at the end).
    pub(crate) fn file_read(&mut self, fd: u32, pos: u64, len: u64) -> Result<Vec<u8>, i32> {
        match self.wasi.files.get(fd) {
            Some(Entry::File { file, read, .. }) => {
                if !*read {
                    return Err(EBADF);
                }
                let mut buf = alloc::vec![0u8; len.min(64 << 10) as usize];
                file.seek(pos).map_err(files::errno)?;
                let n = file.read(&mut buf).map_err(files::errno)?;
                buf.truncate(n);
                Ok(buf)
            }
            Some(Entry::Dir { .. }) => Err(files::EISDIR),
            _ => Err(EBADF),
        }
    }

    /// Writes `data` to file descriptor `fd` at `pos`, or at the end (`None`).
    pub(crate) fn file_write(&mut self, fd: u32, pos: Option<u64>, data: &[u8]) -> Result<(), i32> {
        match self.wasi.files.get(fd) {
            Some(Entry::File { file, write, .. }) => {
                if !*write {
                    return Err(EBADF);
                }
                let at = match pos {
                    Some(p) => p,
                    None => file.metadata().map_err(files::errno)?.size,
                };
                file.seek(at).map_err(files::errno)?;
                file.write_all(data).map_err(files::errno)?;
                // Opened with a sync flag: on the disk before the call returns, as Preview 1.
                if self
                    .wasi
                    .files
                    .desc(fd)
                    .is_some_and(|d| d.flags & SYNCS != 0)
                {
                    libos::fs::sync().map_err(files::errno)?;
                }
                Ok(())
            }
            Some(Entry::Dir { .. }) => Err(files::EISDIR),
            _ => Err(EBADF),
        }
    }
}

impl t::Host for State {
    fn convert_error_code(&mut self, e: FsError) -> wasmtime::Result<t::ErrorCode> {
        match e {
            FsError::Code(c) => Ok(c),
            FsError::Trap(e) => Err(e),
        }
    }
    fn filesystem_error_code(
        &mut self,
        e: Resource<IoError>,
    ) -> wasmtime::Result<Option<t::ErrorCode>> {
        Ok(self.table.get(&e)?.1)
    }
}

impl t::HostDescriptor for State {
    fn read_via_stream(
        &mut self,
        d: Resource<Descriptor>,
        offset: u64,
    ) -> Result<Resource<Input>, FsError> {
        let fd = self.fd(&d)?;
        self.file_read(fd, offset, 0).map_err(code)?;
        Ok(self.table.push(Input::File { fd, pos: offset })?)
    }
    fn write_via_stream(
        &mut self,
        d: Resource<Descriptor>,
        offset: u64,
    ) -> Result<Resource<Output>, FsError> {
        let fd = self.fd(&d)?;
        self.file_write(fd, Some(offset), &[]).map_err(code)?;
        Ok(self.table.push(Output::File {
            fd,
            pos: Some(offset),
        })?)
    }
    fn append_via_stream(&mut self, d: Resource<Descriptor>) -> Result<Resource<Output>, FsError> {
        let fd = self.fd(&d)?;
        self.file_write(fd, None, &[]).map_err(code)?;
        Ok(self.table.push(Output::File { fd, pos: None })?)
    }
    fn advise(
        &mut self,
        d: Resource<Descriptor>,
        _offset: u64,
        _length: u64,
        _advice: t::Advice,
    ) -> Result<(), FsError> {
        // A hint only.
        self.meta(&d).map(drop)
    }
    fn sync_data(&mut self, d: Resource<Descriptor>) -> Result<(), FsError> {
        self.meta(&d)?;
        libos::fs::sync().map_err(|e| code(files::errno(e)))
    }
    fn sync(&mut self, d: Resource<Descriptor>) -> Result<(), FsError> {
        self.sync_data(d)
    }
    fn get_flags(&mut self, d: Resource<Descriptor>) -> Result<t::DescriptorFlags, FsError> {
        let fd = self.fd(&d)?;
        let synced = self.wasi.files.desc(fd).map_or(0, |d| d.flags);
        let mut sync = t::DescriptorFlags::empty();
        for (flag, bit) in SYNC_FLAGS {
            if synced & bit != 0 {
                sync |= flag;
            }
        }
        Ok(sync
            | match self.wasi.files.get(fd) {
                Some(Entry::File { read, write, .. }) => {
                    let mut f = t::DescriptorFlags::empty();
                    if *read {
                        f |= t::DescriptorFlags::READ;
                    }
                    if *write {
                        f |= t::DescriptorFlags::WRITE;
                    }
                    f
                }
                Some(Entry::Dir { .. }) => {
                    t::DescriptorFlags::READ | t::DescriptorFlags::MUTATE_DIRECTORY
                }
                _ => return Err(code(EBADF)),
            })
    }
    fn get_type(&mut self, d: Resource<Descriptor>) -> Result<t::DescriptorType, FsError> {
        Ok(kind(self.meta(&d)?.kind))
    }
    fn set_size(&mut self, d: Resource<Descriptor>, size: u64) -> Result<(), FsError> {
        let fd = self.fd(&d)?;
        match self.wasi.files.get(fd) {
            Some(Entry::File { file, write, .. }) if *write => match file.set_len(size) {
                Ok(()) => Ok(()),
                Err(libos::Error::TooLarge) => Err(code(files::EFBIG)),
                Err(e) => Err(code(files::errno(e))),
            },
            Some(Entry::Dir { .. }) => Err(code(files::EISDIR)),
            _ => Err(code(EBADF)),
        }
    }
    fn set_times(
        &mut self,
        d: Resource<Descriptor>,
        a: t::NewTimestamp,
        m: t::NewTimestamp,
    ) -> Result<(), FsError> {
        let fd = self.fd(&d)?;
        let ts = times(self, a, m);
        let files = &mut self.wasi.files;
        match files.get(fd) {
            Some(Entry::File { file, .. }) => {
                if ts.0.is_none() && ts.1.is_none() {
                    return Ok(());
                }
                file.set_times(ts.0, ts.1)
                    .map_err(|e| code(files::errno(e)))
            }
            Some(Entry::Dir { root, rel, .. }) => {
                let (root, rel) = (*root, rel.clone());
                match files::set_times_path(&files.host(root, &rel), ts) {
                    0 => Ok(()),
                    e => Err(code(e)),
                }
            }
            _ => Err(code(EBADF)),
        }
    }
    fn read(
        &mut self,
        d: Resource<Descriptor>,
        length: u64,
        offset: u64,
    ) -> Result<(Vec<u8>, bool), FsError> {
        let fd = self.fd(&d)?;
        let data = self.file_read(fd, offset, length).map_err(code)?;
        let end = (data.len() as u64) < length;
        Ok((data, end))
    }
    fn write(
        &mut self,
        d: Resource<Descriptor>,
        buffer: Vec<u8>,
        offset: u64,
    ) -> Result<u64, FsError> {
        let fd = self.fd(&d)?;
        self.file_write(fd, Some(offset), &buffer).map_err(code)?;
        Ok(buffer.len() as u64)
    }
    fn read_directory(&mut self, d: Resource<Descriptor>) -> Result<Resource<DirEntries>, FsError> {
        let fd = self.fd(&d)?;
        let files = &mut self.wasi.files;
        let host = match files.get(fd) {
            Some(Entry::Dir { root, rel, .. }) => {
                let (root, rel) = (*root, rel.clone());
                files.host(root, &rel)
            }
            Some(_) => return Err(code(files::ENOTDIR)),
            None => return Err(code(EBADF)),
        };
        let list: Vec<t::DirectoryEntry> = libos::fs::read_dir(&host)
            .map_err(|e| code(files::errno(e)))?
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| t::DirectoryEntry {
                type_: kind(e.kind),
                name: e.name,
            })
            .collect();
        Ok(self.table.push(DirEntries(list.into_iter()))?)
    }
    fn create_directory_at(
        &mut self,
        d: Resource<Descriptor>,
        path: String,
    ) -> Result<(), FsError> {
        let r = self.at(&d, &path, false)?;
        files::create_dir(&r).map_err(code)
    }
    fn stat(&mut self, d: Resource<Descriptor>) -> Result<t::DescriptorStat, FsError> {
        Ok(stat(&self.meta(&d)?))
    }
    fn stat_at(
        &mut self,
        d: Resource<Descriptor>,
        flags: t::PathFlags,
        path: String,
    ) -> Result<t::DescriptorStat, FsError> {
        let r = self.at(&d, &path, flags.contains(t::PathFlags::SYMLINK_FOLLOW))?;
        let m = libos::fs::metadata(&r.host).map_err(|e| code(files::errno(e)))?;
        if r.slash && !m.is_dir() {
            return Err(code(files::ENOTDIR));
        }
        Ok(stat(&m))
    }
    fn set_times_at(
        &mut self,
        d: Resource<Descriptor>,
        flags: t::PathFlags,
        path: String,
        a: t::NewTimestamp,
        m: t::NewTimestamp,
    ) -> Result<(), FsError> {
        let r = self.at(&d, &path, flags.contains(t::PathFlags::SYMLINK_FOLLOW))?;
        let ts = times(self, a, m);
        match files::set_times_path(&r.host, ts) {
            0 => Ok(()),
            e => Err(code(e)),
        }
    }
    fn link_at(
        &mut self,
        d: Resource<Descriptor>,
        flags: t::PathFlags,
        old: String,
        to: Resource<Descriptor>,
        new: String,
    ) -> Result<(), FsError> {
        // A hard link names the file itself: following a link first is refused (ADR-41).
        if flags.contains(t::PathFlags::SYMLINK_FOLLOW) {
            return Err(code(crate::wasi::EINVAL));
        }
        let from = self.at(&d, &old, false)?;
        let to = self.at(&to, &new, false)?;
        files::link(&from, &to).map_err(code)
    }
    fn open_at(
        &mut self,
        d: Resource<Descriptor>,
        flags: t::PathFlags,
        path: String,
        open: t::OpenFlags,
        dflags: t::DescriptorFlags,
    ) -> Result<Resource<Descriptor>, FsError> {
        let r = self.at(&d, &path, flags.contains(t::PathFlags::SYMLINK_FOLLOW))?;
        let (creat, dir, excl, trunc) = (
            files::O_CREAT,
            files::O_DIRECTORY,
            files::O_EXCL,
            files::O_TRUNC,
        );
        let mut oflags = 0;
        for (on, bit) in [
            (open.contains(t::OpenFlags::CREATE), creat),
            (open.contains(t::OpenFlags::DIRECTORY), dir),
            (open.contains(t::OpenFlags::EXCLUSIVE), excl),
            (open.contains(t::OpenFlags::TRUNCATE), trunc),
        ] {
            if on {
                oflags |= bit;
            }
        }
        let read = dflags.contains(t::DescriptorFlags::READ);
        let write = dflags.contains(t::DescriptorFlags::WRITE);
        let entry = files::open(r, oflags, read, write, false).map_err(code)?;
        let sync = SYNC_FLAGS
            .iter()
            .filter(|(flag, _)| dflags.contains(*flag))
            .fold(0, |all, (_, bit)| all | bit);
        let fd = self.wasi.files.add(entry, sync).map_err(code)?;
        Ok(self.table.push(Descriptor(fd))?)
    }
    fn readlink_at(&mut self, d: Resource<Descriptor>, path: String) -> Result<String, FsError> {
        let r = self.at(&d, &path, false)?;
        libos::fs::read_link(&r.host).map_err(|e| code(files::errno(e)))
    }
    fn remove_directory_at(
        &mut self,
        d: Resource<Descriptor>,
        path: String,
    ) -> Result<(), FsError> {
        let r = self.at(&d, &path, false)?;
        files::remove_dir(&r).map_err(code)
    }
    fn rename_at(
        &mut self,
        d: Resource<Descriptor>,
        old: String,
        to: Resource<Descriptor>,
        new: String,
    ) -> Result<(), FsError> {
        // A symbolic link is renamed itself, never what it names.
        let from = self.at(&d, &old, false)?;
        let to = self.at(&to, &new, false)?;
        files::rename(&from, &to).map_err(code)
    }
    fn symlink_at(
        &mut self,
        d: Resource<Descriptor>,
        target: String,
        path: String,
    ) -> Result<(), FsError> {
        files::symlink_target(&target).map_err(code)?;
        let r = self.at(&d, &path, false)?;
        files::symlink(&target, &r).map_err(code)
    }
    fn unlink_file_at(&mut self, d: Resource<Descriptor>, path: String) -> Result<(), FsError> {
        let r = self.at(&d, &path, false)?;
        files::unlink(&r).map_err(code)
    }
    fn is_same_object(
        &mut self,
        a: Resource<Descriptor>,
        b: Resource<Descriptor>,
    ) -> wasmtime::Result<bool> {
        Ok(match (self.meta(&a), self.meta(&b)) {
            (Ok(x), Ok(y)) => x.dev == y.dev && x.ino == y.ino,
            _ => false,
        })
    }
    fn metadata_hash(&mut self, d: Resource<Descriptor>) -> Result<t::MetadataHashValue, FsError> {
        Ok(hash(&self.meta(&d)?))
    }
    fn metadata_hash_at(
        &mut self,
        d: Resource<Descriptor>,
        flags: t::PathFlags,
        path: String,
    ) -> Result<t::MetadataHashValue, FsError> {
        let r = self.at(&d, &path, flags.contains(t::PathFlags::SYMLINK_FOLLOW))?;
        let m = libos::fs::metadata(&r.host).map_err(|e| code(files::errno(e)))?;
        Ok(hash(&m))
    }
    fn drop(&mut self, d: Resource<Descriptor>) -> wasmtime::Result<()> {
        let fd = self.table.delete(d)?.0;
        // A given directory stays: `get-directories` hands it out again.
        let files = &mut self.wasi.files;
        if !matches!(files.get(fd), Some(Entry::Dir { preopen: true, .. }))
            && let Some(slot) = files.fds.get_mut(fd as usize)
        {
            *slot = None;
        }
        Ok(())
    }
}

impl t::HostDirectoryEntryStream for State {
    fn read_directory_entry(
        &mut self,
        s: Resource<DirEntries>,
    ) -> Result<Option<t::DirectoryEntry>, FsError> {
        Ok(self.table.get_mut(&s)?.0.next())
    }
    fn drop(&mut self, s: Resource<DirEntries>) -> wasmtime::Result<()> {
        self.table.delete(s)?;
        Ok(())
    }
}

impl preopens::Host for State {
    fn get_directories(&mut self) -> wasmtime::Result<Vec<(Resource<Descriptor>, String)>> {
        let files = &self.wasi.files;
        let given: Vec<(u32, String)> = (0..files.fds.len())
            .filter_map(|fd| match files.fds[fd].as_ref().map(|d| &d.entry) {
                Some(Entry::Dir {
                    root,
                    preopen: true,
                    ..
                }) => Some((fd as u32, files.roots[*root].1.clone())),
                _ => None,
            })
            .collect();
        let mut out = Vec::new();
        for (fd, name) in given {
            out.push((self.table.push(Descriptor(fd))?, name));
        }
        Ok(out)
    }
}
