//! The file system interface: what `fs` needs from a file system, so another one can
//! be added or replace ext2. ext2 on the disk is mounted at `/`, a RAM file system at `/tmp`.
//! This adds permissions at this layer, without changing the application interface.

use alloc::string::String;
use alloc::vec::Vec;

pub use ext2::{Entry, Error, Kind, Owner, Stat};

use crate::cache::Cache;

pub trait Vfs {
    fn root(&self) -> u32;
    fn lookup(&mut self, dir: u32, name: &str) -> Result<u32, Error>;
    fn stat(&mut self, ino: u32) -> Result<Stat, Error>;
    fn read(&mut self, ino: u32, pos: u64, buf: &mut [u8]) -> Result<usize, Error>;
    fn write(&mut self, ino: u32, pos: u64, data: &[u8], now: u32) -> Result<usize, Error>;
    /// Sets the file's size (any size; growing reads as zeros).
    fn truncate(&mut self, ino: u32, size: u64, now: u32) -> Result<(), Error>;
    /// Sets the access and/or modification time: (seconds, nanoseconds).
    fn set_times(
        &mut self,
        ino: u32,
        atime: Option<(u32, u32)>,
        mtime: Option<(u32, u32)>,
    ) -> Result<(), Error>;
    /// The entry at `pos` and the position of the next, `None` at the end.
    fn readdir(&mut self, ino: u32, pos: u64) -> Result<Option<(Entry, u64)>, Error>;
    fn create(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error>;
    fn mkdir(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error>;
    /// `chmod` (permission bits) and `chown` (owner, group).
    fn set_attr(
        &mut self,
        ino: u32,
        perm: Option<u16>,
        owner: Option<(u32, u32)>,
    ) -> Result<(), Error>;
    fn unlink(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error>;
    /// removes file `name` but keeps it for the handles still open on it (its
    /// number); `release` frees it once the last one closes. Freed at once, a later write
    /// through such a handle took a block for a free inode (ext2), or wrote into the next file
    /// given the same number (both file systems reuse numbers).
    fn unlink_keep(&mut self, dir: u32, name: &str, now: u32) -> Result<u32, Error>;
    fn release(&mut self, ino: u32, now: u32) -> Result<(), Error>;
    fn rmdir(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error>;
    fn rename(
        &mut self,
        dir: u32,
        name: &str,
        to: u32,
        to_name: &str,
        now: u32,
    ) -> Result<(), Error>;
    fn sync(&mut self) -> Result<(), Error>;
    /// Total and free bytes.
    fn statfs(&self) -> (u64, u64);
}

impl Vfs for ext2::Ext2<Cache> {
    fn root(&self) -> u32 {
        2
    }
    fn lookup(&mut self, dir: u32, name: &str) -> Result<u32, Error> {
        ext2::Ext2::lookup(self, dir, name)
    }
    fn stat(&mut self, ino: u32) -> Result<Stat, Error> {
        ext2::Ext2::stat(self, ino)
    }
    fn read(&mut self, ino: u32, pos: u64, buf: &mut [u8]) -> Result<usize, Error> {
        ext2::Ext2::read(self, ino, pos, buf)
    }
    fn write(&mut self, ino: u32, pos: u64, data: &[u8], now: u32) -> Result<usize, Error> {
        ext2::Ext2::write(self, ino, pos, data, now)
    }
    fn truncate(&mut self, ino: u32, size: u64, now: u32) -> Result<(), Error> {
        ext2::Ext2::truncate(self, ino, size, now)
    }
    fn set_times(
        &mut self,
        ino: u32,
        atime: Option<(u32, u32)>,
        mtime: Option<(u32, u32)>,
    ) -> Result<(), Error> {
        ext2::Ext2::set_times(self, ino, atime, mtime)
    }
    fn readdir(&mut self, ino: u32, pos: u64) -> Result<Option<(Entry, u64)>, Error> {
        ext2::Ext2::readdir(self, ino, pos)
    }
    fn create(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error> {
        ext2::Ext2::create(self, dir, name, owner, now)
    }
    fn mkdir(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error> {
        ext2::Ext2::mkdir(self, dir, name, owner, now)
    }
    fn set_attr(
        &mut self,
        ino: u32,
        perm: Option<u16>,
        owner: Option<(u32, u32)>,
    ) -> Result<(), Error> {
        ext2::Ext2::set_attr(self, ino, perm, owner)
    }
    fn unlink(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error> {
        ext2::Ext2::unlink(self, dir, name, now)
    }
    fn unlink_keep(&mut self, dir: u32, name: &str, now: u32) -> Result<u32, Error> {
        ext2::Ext2::unlink_keep(self, dir, name, now)
    }
    fn release(&mut self, ino: u32, now: u32) -> Result<(), Error> {
        ext2::Ext2::release(self, ino, now)
    }
    fn rmdir(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error> {
        ext2::Ext2::rmdir(self, dir, name, now)
    }
    fn rename(
        &mut self,
        dir: u32,
        name: &str,
        to: u32,
        to_name: &str,
        now: u32,
    ) -> Result<(), Error> {
        ext2::Ext2::rename(self, dir, name, to, to_name, now)
    }
    fn sync(&mut self) -> Result<(), Error> {
        ext2::Ext2::sync(self)?;
        self.blocks_mut().flush().map_err(|_| Error::Io)
    }
    fn statfs(&self) -> (u64, u64) {
        let (total, free) = ext2::Ext2::statfs(self);
        (total * ext2::BLOCK as u64, free * ext2::BLOCK as u64)
    }
}

/// `/tmp`: files in RAM, gone at power off, at most `limit` bytes of file data.
pub struct RamFs {
    nodes: Vec<Option<Node>>,
    used: usize,
    limit: usize,
}

struct Node {
    kind: Kind,
    owner: Owner,
    parent: u32,
    name: String,
    data: Vec<u8>,
    mtime: u32,
    /// nanoseconds of `mtime`, and the access time.
    mtime_ns: u32,
    atime: (u32, u32),
    children: Vec<u32>,
}

impl RamFs {
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// `tmp_kib=` in `/etc/fs`: files already there stay.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    pub fn new(limit: usize) -> RamFs {
        // `/tmp`: everyone may create files; only a file's owner may remove it (sticky bit).
        let root = Node {
            kind: Kind::Dir,
            owner: Owner {
                uid: 0,
                gid: 0,
                perm: 0o1777,
            },
            parent: 1,
            name: String::new(),
            data: Vec::new(),
            mtime: 0,
            mtime_ns: 0,
            atime: (0, 0),
            children: Vec::new(),
        };
        // Index 0 is unused so that 0 is never a valid inode.
        RamFs {
            nodes: alloc::vec![None, Some(root)],
            used: 0,
            limit,
        }
    }

    fn node(&mut self, ino: u32) -> Result<&mut Node, Error> {
        self.nodes
            .get_mut(ino as usize)
            .and_then(Option::as_mut)
            .ok_or(Error::NotFound)
    }

    fn dir(&mut self, ino: u32) -> Result<&mut Node, Error> {
        let n = self.node(ino)?;
        if n.kind != Kind::Dir {
            return Err(Error::NotDir);
        }
        Ok(n)
    }

    fn add(
        &mut self,
        dir: u32,
        name: &str,
        kind: Kind,
        owner: Owner,
        now: u32,
    ) -> Result<u32, Error> {
        if name.is_empty() || name.len() > 255 {
            return Err(Error::NameTooLong);
        }
        if self.lookup(dir, name).is_ok() {
            return Err(Error::Exists);
        }
        self.dir(dir)?;
        let ino = match self.nodes.iter().skip(2).position(Option::is_none) {
            Some(i) => i + 2,
            None => {
                self.nodes.push(None);
                self.nodes.len() - 1
            }
        } as u32;
        self.nodes[ino as usize] = Some(Node {
            kind,
            owner,
            parent: dir,
            name: name.into(),
            data: Vec::new(),
            mtime: now,
            mtime_ns: 0,
            atime: (now, 0),
            children: Vec::new(),
        });
        let d = self.dir(dir)?;
        d.children.push(ino);
        (d.mtime, d.mtime_ns) = (now, 0);
        Ok(ino)
    }

    fn remove(&mut self, dir: u32, name: &str, kind: Kind, now: u32) -> Result<(), Error> {
        let ino = self.lookup(dir, name)?;
        let n = self.node(ino)?;
        match (kind, n.kind) {
            (Kind::Dir, Kind::Dir) if !n.children.is_empty() => return Err(Error::NotEmpty),
            (Kind::Dir, Kind::Dir) | (Kind::File, Kind::File) => {}
            (Kind::Dir, _) => return Err(Error::NotDir),
            _ => return Err(Error::IsDir),
        }
        self.used -= n.data.capacity();
        self.nodes[ino as usize] = None;
        let d = self.dir(dir)?;
        d.children.retain(|&c| c != ino);
        (d.mtime, d.mtime_ns) = (now, 0);
        Ok(())
    }
}

impl Vfs for RamFs {
    fn root(&self) -> u32 {
        1
    }
    fn lookup(&mut self, dir: u32, name: &str) -> Result<u32, Error> {
        let d = self.dir(dir)?;
        match name {
            "." => return Ok(dir),
            ".." => return Ok(d.parent),
            _ => {}
        }
        let children = d.children.clone();
        children
            .into_iter()
            .find(|&c| {
                self.nodes[c as usize]
                    .as_ref()
                    .is_some_and(|n| n.name == name)
            })
            .ok_or(Error::NotFound)
    }
    fn stat(&mut self, ino: u32) -> Result<Stat, Error> {
        let n = self.node(ino)?;
        Ok(Stat {
            ino,
            size: n.data.len() as u64,
            kind: n.kind,
            mtime: n.mtime,
            mtime_ns: n.mtime_ns,
            atime: n.atime.0,
            atime_ns: n.atime.1,
            links: 1,
            uid: n.owner.uid,
            gid: n.owner.gid,
            perm: n.owner.perm,
        })
    }
    fn read(&mut self, ino: u32, pos: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let n = self.node(ino)?;
        if n.kind == Kind::Dir {
            return Err(Error::IsDir);
        }
        let from = (pos as usize).min(n.data.len());
        let len = buf.len().min(n.data.len() - from);
        buf[..len].copy_from_slice(&n.data[from..from + len]);
        Ok(len)
    }
    fn write(&mut self, ino: u32, pos: u64, data: &[u8], now: u32) -> Result<usize, Error> {
        let (used, limit) = (self.used, self.limit);
        let n = self.node(ino)?;
        if n.kind == Kind::Dir {
            return Err(Error::IsDir);
        }
        let end = pos as usize + data.len();
        if end > n.data.len() {
            let more = end - n.data.len();
            // Before `try_reserve`, which may already grow the buffer.
            let before = n.data.capacity();
            if used + more > limit || n.data.try_reserve(more).is_err() {
                return Err(Error::NoSpace);
            }
            n.data.resize(end, 0);
            let grown = n.data.capacity() - before;
            n.data[pos as usize..end].copy_from_slice(data);
            (n.mtime, n.mtime_ns) = (now, 0);
            self.used += grown;
        } else {
            n.data[pos as usize..end].copy_from_slice(data);
            (n.mtime, n.mtime_ns) = (now, 0);
        }
        Ok(data.len())
    }
    fn truncate(&mut self, ino: u32, size: u64, now: u32) -> Result<(), Error> {
        let (used, limit) = (self.used, self.limit);
        let n = self.node(ino)?;
        if n.kind == Kind::Dir {
            return Err(Error::IsDir);
        }
        let size = usize::try_from(size).map_err(|_| Error::NoSpace)?;
        let before = n.data.capacity();
        if size == 0 {
            n.data = Vec::new();
        } else if size <= n.data.len() {
            n.data.truncate(size);
            n.data.shrink_to_fit();
        } else {
            let more = size - n.data.len();
            // Checked: a size near u64::MAX must not wrap past the limit.
            if used.checked_add(more).is_none_or(|t| t > limit)
                || n.data.try_reserve_exact(more).is_err()
            {
                return Err(Error::NoSpace);
            }
            n.data.resize(size, 0);
        }
        (n.mtime, n.mtime_ns) = (now, 0);
        let after = n.data.capacity();
        self.used = self.used + after - before;
        Ok(())
    }
    fn set_times(
        &mut self,
        ino: u32,
        atime: Option<(u32, u32)>,
        mtime: Option<(u32, u32)>,
    ) -> Result<(), Error> {
        let n = self.node(ino)?;
        if let Some(t) = atime {
            n.atime = t;
        }
        if let Some((s, ns)) = mtime {
            (n.mtime, n.mtime_ns) = (s, ns);
        }
        Ok(())
    }
    fn readdir(&mut self, ino: u32, pos: u64) -> Result<Option<(Entry, u64)>, Error> {
        let d = self.dir(ino)?;
        let (parent, children) = (d.parent, d.children.clone());
        let entry = match pos {
            0 => Entry {
                ino,
                kind: Kind::Dir,
                name: ".".into(),
            },
            1 => Entry {
                ino: parent,
                kind: Kind::Dir,
                name: "..".into(),
            },
            p => match children.get(p as usize - 2) {
                Some(&c) => {
                    let n = self.node(c)?;
                    Entry {
                        ino: c,
                        kind: n.kind,
                        name: n.name.clone(),
                    }
                }
                None => return Ok(None),
            },
        };
        Ok(Some((entry, pos + 1)))
    }
    fn create(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error> {
        self.add(dir, name, Kind::File, owner, now)
    }
    fn mkdir(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error> {
        self.add(dir, name, Kind::Dir, owner, now)
    }
    fn set_attr(
        &mut self,
        ino: u32,
        perm: Option<u16>,
        owner: Option<(u32, u32)>,
    ) -> Result<(), Error> {
        let n = self.node(ino)?;
        if let Some(p) = perm {
            n.owner.perm = p & 0o7777;
        }
        if let Some((uid, gid)) = owner {
            (n.owner.uid, n.owner.gid) = (uid, gid);
        }
        Ok(())
    }
    fn unlink(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error> {
        self.remove(dir, name, Kind::File, now)
    }
    fn unlink_keep(&mut self, dir: u32, name: &str, now: u32) -> Result<u32, Error> {
        let ino = self.lookup(dir, name)?;
        if self.node(ino)?.kind != Kind::File {
            return Err(Error::IsDir);
        }
        let d = self.dir(dir)?;
        d.children.retain(|&c| c != ino);
        (d.mtime, d.mtime_ns) = (now, 0);
        // Parent 0: in no directory, its number still taken until released.
        if let Some(Some(n)) = self.nodes.get_mut(ino as usize) {
            n.parent = 0;
        }
        Ok(ino)
    }
    fn release(&mut self, ino: u32, _now: u32) -> Result<(), Error> {
        if let Some(slot) = self.nodes.get_mut(ino as usize)
            && slot.as_ref().is_some_and(|n| n.parent == 0)
        {
            self.used -= slot.as_ref().map_or(0, |n| n.data.capacity());
            *slot = None;
        }
        Ok(())
    }
    fn rmdir(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error> {
        self.remove(dir, name, Kind::Dir, now)
    }
    fn rename(
        &mut self,
        dir: u32,
        name: &str,
        to: u32,
        to_name: &str,
        now: u32,
    ) -> Result<(), Error> {
        let ino = self.lookup(dir, name)?;
        if dir == to && name == to_name {
            return Ok(());
        }
        self.dir(to)?;
        // A directory must not move into itself or below it.
        let mut up = to;
        while up != 1 {
            if up == ino {
                return Err(Error::Invalid);
            }
            up = self.node(up)?.parent;
        }
        // As POSIX's rename: a file replaces a file, a directory an empty one.
        if let Ok(old) = self.lookup(to, to_name) {
            if old == ino {
                return Ok(());
            }
            match (self.node(ino)?.kind, self.node(old)?.kind) {
                (Kind::Dir, Kind::Dir) => self.rmdir(to, to_name, now)?,
                (Kind::Dir, _) => return Err(Error::NotDir),
                (_, Kind::Dir) => return Err(Error::IsDir),
                _ => self.unlink(to, to_name, now)?,
            }
        }
        self.dir(dir)?.children.retain(|&c| c != ino);
        self.dir(to)?.children.push(ino);
        let n = self.node(ino)?;
        n.parent = to;
        n.name = to_name.into();
        Ok(())
    }
    fn sync(&mut self) -> Result<(), Error> {
        Ok(())
    }
    fn statfs(&self) -> (u64, u64) {
        (self.limit as u64, (self.limit - self.used) as u64)
    }
}
