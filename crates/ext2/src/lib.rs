//! ext2, read and write, over any block cache
//! (`Blocks`). Written for 4 KiB blocks (what `mke2fs -b 4096` makes); the host tests run it
//! against `mke2fs` images and check them with `e2fsck`. No htree directories (`dir_index`),
//! no extended attributes. ADR-52: an ext3 journal if the file system has one
//! (`journal`): metadata goes through it, file data before it; the caller writes (`Plan`).
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod journal;

use alloc::string::String;
use alloc::vec::Vec;

pub const BLOCK: usize = 4096;
const SUPERBLOCK_MAGIC: u16 = 0xef53;
const ROOT: u32 = 2;
/// Block pointers in an inode: 12 direct, then single, double, triple indirect.
const DIRECT: usize = 12;
const PER_BLOCK: u64 = (BLOCK / 4) as u64;
const NAME_MAX: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Io,
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    NoSpace,
    NameTooLong,
    TooLarge,
    /// Not an ext2 file system, or on-disk structures that make no sense.
    Corrupt,
    /// A directory cannot move into itself or below itself.
    Invalid,
    /// ADR-62: a change to a file system mounted read-only (`fs`'s system slot).
    ReadOnly,
}

/// The block cache the file system runs on. Blocks are `BLOCK` bytes.
pub trait Blocks {
    /// Block `n`, read if not cached; valid until the next call.
    fn get(&mut self, n: u64) -> Result<&mut [u8], Error>;
    /// Block `n` (the last one returned by `get`) was modified: metadata (journaled).
    fn dirty(&mut self, n: u64);
    /// Block `n` was modified: file data, written before the metadata that points at it and
    /// never journaled (ordered mode). Also replayed blocks (already committed).
    fn dirty_data(&mut self, n: u64) {
        self.dirty(n);
    }
    /// ADR-52: the file system's journal, once replayed: the cache writes its
    /// metadata through it from now on (`journal::Plan`).
    fn journal(&mut self, _journal: journal::Journal) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A symbolic link (ADR-41): kept and read here, never followed.
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy)]
pub struct Stat {
    pub ino: u32,
    pub size: u64,
    pub kind: Kind,
    pub mtime: u32,
    /// the nanoseconds of `mtime`, and the access time (WASI's timestamps are in
    /// nanoseconds; kept in the large inode's extra fields).
    pub mtime_ns: u32,
    pub atime: u32,
    pub atime_ns: u32,
    pub links: u16,
    pub uid: u32,
    pub gid: u32,
    /// Permission bits: rwx for owner, group and other, plus setuid, setgid, sticky (0o7777).
    pub perm: u16,
}

/// The owner and permissions of a new file or directory.
#[derive(Debug, Clone, Copy)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    pub perm: u16,
}

/// One directory entry, as `readdir` returns it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub ino: u32,
    pub kind: Kind,
    pub name: String,
}

#[derive(Clone, Copy)]
struct Group {
    block_bitmap: u32,
    inode_bitmap: u32,
    inode_table: u32,
    free_blocks: u16,
    free_inodes: u16,
    used_dirs: u16,
    /// where the next block search starts (after the last block taken; not on the
    /// disk). A search from bit 0 for every block made writes on a fuller disk 35 % slower.
    block_hint: u32,
}

/// The fields of an inode the file system touches.
#[derive(Clone, Copy)]
struct Inode {
    mode: u16,
    uid: u16,
    gid: u16,
    size: u64,
    mtime: u32,
    atime: u32,
    /// Nanoseconds of the times, in a large inode's extra fields (`i_mtime_extra`,
    /// `i_atime_extra`); `extra` is its `i_extra_isize`, 0 when the inode has none.
    mtime_ns: u32,
    atime_ns: u32,
    extra: u16,
    links: u16,
    /// 512-byte sectors in use (what `i_blocks` counts).
    sectors: u32,
    block: [u32; 15],
}

/// `i_extra_isize` that holds `i_atime_extra` (fields up to byte 144 of the inode).
const EXTRA_TIMES: u16 = 16;
/// What mke2fs gives large inodes (`Desired extra isize`).
const EXTRA_DEFAULT: u16 = 32;

impl Inode {
    /// Changed now: the modification time in whole seconds.
    fn touch(&mut self, now: u32) {
        self.mtime = now;
        self.mtime_ns = 0;
    }

    fn kind(&self) -> Kind {
        match self.mode & 0xf000 {
            0x8000 => Kind::File,
            0x4000 => Kind::Dir,
            0xa000 => Kind::Symlink,
            _ => Kind::Other,
        }
    }

    /// A symbolic link whose target lies in `block` itself (a "fast" one, under 60 bytes):
    /// those bytes are no block numbers.
    fn fast_symlink(&self) -> bool {
        self.kind() == Kind::Symlink && self.sectors == 0
    }
}

/// The longest target of a symbolic link: one block, less its final NUL.
pub const SYMLINK_MAX: usize = BLOCK - 1;
/// The most links ext2 gives an inode (`EXT2_LINK_MAX`).
const LINK_MAX: u16 = 65_000;

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Data is read and written in regular files only: a directory is `IsDir`; a symbolic link's
/// `block` may hold its target, not block numbers (ADR-41).
fn file_only(inode: &Inode) -> Result<(), Error> {
    match inode.kind() {
        Kind::File => Ok(()),
        Kind::Dir => Err(Error::IsDir),
        _ => Err(Error::Invalid),
    }
}

pub struct Ext2<B: Blocks> {
    blocks: B,
    inodes_count: u32,
    blocks_count: u32,
    free_blocks: u32,
    free_inodes: u32,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_size: usize,
    groups: Vec<Group>,
    /// Superblock or group descriptors changed; written back by `sync`.
    meta_dirty: bool,
    /// ADR-52: blocks freed since the last committed transaction (`committed`).
    /// Not given out again until then: as file data they would be written before the commit,
    /// over what the committed metadata still says they hold (JBD2 keeps the same rule).
    held: alloc::collections::BTreeSet<u32>,
    /// It has a journal (only then are freed blocks `held`).
    journaled: bool,
}

impl<B: Blocks> Ext2<B> {
    /// Reads the superblock and group descriptors; with a journal, replays it first.
    pub fn mount(blocks: B) -> Result<Ext2<B>, Error> {
        let (mut fs, journal_inode) = Self::load(blocks)?;
        let Some(ino) = journal_inode else {
            return Ok(fs);
        };
        let (journal, replayed) = fs.open_journal(ino)?;
        if replayed {
            // The superblock and group descriptors may be among the blocks replayed.
            let Ext2 { blocks, .. } = fs;
            fs = Self::load(blocks)?.0;
        }
        fs.blocks.journal(journal);
        fs.journaled = true;
        // Using the journal, as Linux marks it while mounted (`needs_recovery`).
        let sb = fs.blocks.get(0)?;
        let incompat = u32_at(&sb[1024..], 96);
        if incompat & 0x0004 == 0 {
            put32(sb, 1024 + 96, incompat | 0x0004);
            fs.blocks.dirty(0);
        }
        Ok(fs)
    }

    /// The superblock and group descriptors, and the journal's inode if there is one.
    fn load(mut blocks: B) -> Result<(Ext2<B>, Option<u32>), Error> {
        let sb = blocks.get(0)?;
        let sb = &sb[1024..2048];
        if u16_at(sb, 56) != SUPERBLOCK_MAGIC || u32_at(sb, 24) != 2 {
            return Err(Error::Corrupt); // not ext2, or not 4 KiB blocks
        }
        // Incompatible features other than `filetype` and (with a journal) `needs_recovery`.
        if u32_at(sb, 96) & !(0x0002 | 0x0004) != 0 {
            return Err(Error::Corrupt);
        }
        let journal_inode = (u32_at(sb, 92) & 0x0004 != 0).then(|| u32_at(sb, 224));
        if journal_inode.is_none() && u32_at(sb, 96) & 0x0004 != 0 {
            return Err(Error::Corrupt);
        }
        let mut fs = Ext2 {
            inodes_count: u32_at(sb, 0),
            blocks_count: u32_at(sb, 4),
            free_blocks: u32_at(sb, 12),
            free_inodes: u32_at(sb, 16),
            blocks_per_group: u32_at(sb, 32),
            inodes_per_group: u32_at(sb, 40),
            inode_size: if u32_at(sb, 76) >= 1 {
                u16_at(sb, 88) as usize
            } else {
                128
            },
            groups: Vec::new(),
            meta_dirty: false,
            held: alloc::collections::BTreeSet::new(),
            journaled: false,
            blocks,
        };
        if fs.blocks_per_group == 0 || fs.inodes_per_group == 0 || fs.inode_size < 128 {
            return Err(Error::Corrupt);
        }
        let ngroups = fs.blocks_count.div_ceil(fs.blocks_per_group) as usize;
        for g in 0..ngroups {
            let b = fs.blocks.get(1 + (g * 32 / BLOCK) as u64)?;
            let d = &b[g * 32 % BLOCK..];
            fs.groups.push(Group {
                block_bitmap: u32_at(d, 0),
                inode_bitmap: u32_at(d, 4),
                inode_table: u32_at(d, 8),
                free_blocks: u16_at(d, 12),
                free_inodes: u16_at(d, 14),
                used_dirs: u16_at(d, 16),
                block_hint: 0,
            });
        }
        Ok((fs, journal_inode))
    }

    /// ADR-52: finds the journal (inode `ino`'s blocks) and replays what it holds
    /// (written home as data: already committed): the journal, and whether anything was.
    fn open_journal(&mut self, ino: u32) -> Result<(journal::Journal, bool), Error> {
        let mut inode = self.read_inode(ino)?;
        let n = inode.size.div_ceil(BLOCK as u64);
        let mut map = Vec::with_capacity(n as usize);
        for i in 0..n {
            match self.bmap(ino, &mut inode, i, false)? {
                0 => return Err(Error::Corrupt),
                b => map.push(b as u64),
            }
        }
        let sb = self
            .blocks
            .get(*map.first().ok_or(Error::Corrupt)?)?
            .to_vec();
        let mut journal = journal::Journal::open(map, &sb)?;
        let (pending, sequence) = {
            let blocks = &mut self.blocks;
            journal.pending(&mut |n| blocks.get(n).map(|b| b.to_vec()))?
        };
        for (home, data) in &pending {
            if *home >= self.blocks_count as u64 {
                return Err(Error::Corrupt);
            }
            self.blocks.get(*home)?.copy_from_slice(data);
            self.blocks.dirty_data(*home);
        }
        // The journal keeps the transaction until the next one replaces it, after these homes
        // are written (the caller's next flush writes data first): a crash meanwhile replays
        // it again. Its next sequence follows the last replayed.
        journal.sequence = sequence;
        Ok((journal, !pending.is_empty()))
    }

    pub fn blocks_mut(&mut self) -> &mut B {
        &mut self.blocks
    }

    /// Total and free blocks.
    pub fn statfs(&self) -> (u64, u64) {
        (self.blocks_count as u64, self.free_blocks as u64)
    }

    /// ADR-52: the caller's last flush committed: blocks freed before it may be
    /// given out again.
    pub fn committed(&mut self) {
        self.held.clear();
    }

    /// Writes the superblock and group descriptors back if they changed.
    pub fn sync(&mut self) -> Result<(), Error> {
        if !self.meta_dirty {
            return Ok(());
        }
        let (fb, fi) = (self.free_blocks, self.free_inodes);
        let sb = self.blocks.get(0)?;
        put32(sb, 1024 + 12, fb);
        put32(sb, 1024 + 16, fi);
        self.blocks.dirty(0);
        for (g, group) in self.groups.clone().iter().enumerate() {
            let n = 1 + (g * 32 / BLOCK) as u64;
            let b = self.blocks.get(n)?;
            let d = &mut b[g * 32 % BLOCK..];
            put16(d, 12, group.free_blocks);
            put16(d, 14, group.free_inodes);
            put16(d, 16, group.used_dirs);
            self.blocks.dirty(n);
        }
        self.meta_dirty = false;
        Ok(())
    }

    // ---- inodes ----

    fn inode_at(&self, ino: u32) -> Result<(u64, usize), Error> {
        if ino == 0 || ino > self.inodes_count {
            return Err(Error::Corrupt);
        }
        let index = (ino - 1) as usize;
        let group = &self.groups[index / self.inodes_per_group as usize];
        let byte = (index % self.inodes_per_group as usize) * self.inode_size;
        Ok((
            group.inode_table as u64 + (byte / BLOCK) as u64,
            byte % BLOCK,
        ))
    }

    fn read_inode(&mut self, ino: u32) -> Result<Inode, Error> {
        let (block, at) = self.inode_at(ino)?;
        let size = self.inode_size;
        let b = self.blocks.get(block)?;
        let d = &b[at..at + size];
        let extra = if size > 128 { u16_at(d, 128) } else { 0 };
        let ns = |at: usize, need: u16| {
            if extra >= need && at + 4 <= size {
                (u32_at(d, at) >> 2).min(999_999_999)
            } else {
                0
            }
        };
        let mut inode = Inode {
            mode: u16_at(d, 0),
            uid: u16_at(d, 2),
            gid: u16_at(d, 24),
            size: u32_at(d, 4) as u64,
            mtime: u32_at(d, 16),
            atime: u32_at(d, 8),
            mtime_ns: ns(136, 12),
            atime_ns: ns(140, EXTRA_TIMES),
            extra,
            links: u16_at(d, 26),
            sectors: u32_at(d, 28),
            block: [0; 15],
        };
        if inode.kind() == Kind::File {
            inode.size |= (u32_at(d, 108) as u64) << 32;
        }
        for (i, p) in inode.block.iter_mut().enumerate() {
            *p = u32_at(d, 40 + 4 * i);
        }
        Ok(inode)
    }

    fn write_inode(&mut self, ino: u32, inode: &Inode) -> Result<(), Error> {
        let (block, at) = self.inode_at(ino)?;
        let size = self.inode_size;
        let b = self.blocks.get(block)?;
        let d = &mut b[at..at + size];
        put16(d, 0, inode.mode);
        put16(d, 2, inode.uid);
        put16(d, 24, inode.gid);
        put32(d, 4, inode.size as u32);
        put32(d, 8, inode.atime);
        put32(d, 16, inode.mtime);
        if size > 128 && inode.extra >= EXTRA_TIMES {
            put16(d, 128, inode.extra);
            // The low two bits extend the seconds' epoch: kept as they are.
            let keep = |v: u32| v & 3;
            let (m, a) = (keep(u32_at(d, 136)), keep(u32_at(d, 140)));
            put32(d, 136, inode.mtime_ns << 2 | m);
            put32(d, 140, inode.atime_ns << 2 | a);
        }
        put16(d, 26, inode.links);
        put32(d, 28, inode.sectors);
        for (i, p) in inode.block.iter().enumerate() {
            put32(d, 40 + 4 * i, *p);
        }
        put32(
            d,
            108,
            if inode.kind() == Kind::File {
                (inode.size >> 32) as u32
            } else {
                0
            },
        );
        self.blocks.dirty(block);
        Ok(())
    }

    /// A fresh inode of `kind` (`0x8000` file, `0x4000` directory), all other fields zero.
    fn new_inode(&mut self, ino: u32, kind: u16, owner: Owner, now: u32) -> Result<(), Error> {
        let (block, at) = self.inode_at(ino)?;
        let size = self.inode_size;
        let b = self.blocks.get(block)?;
        b[at..at + size].fill(0);
        put16(b, at, kind | (owner.perm & 0o7777));
        put16(b, at + 2, owner.uid as u16);
        put16(b, at + 24, owner.gid as u16);
        put32(b, at + 8, now); // atime
        put32(b, at + 12, now); // ctime
        put32(b, at + 16, now); // mtime
        self.blocks.dirty(block);
        Ok(())
    }

    pub fn stat(&mut self, ino: u32) -> Result<Stat, Error> {
        let inode = self.read_inode(ino)?;
        Ok(Stat {
            ino,
            size: inode.size,
            kind: inode.kind(),
            mtime: inode.mtime,
            mtime_ns: inode.mtime_ns,
            atime: inode.atime,
            atime_ns: inode.atime_ns,
            links: inode.links,
            uid: inode.uid as u32,
            gid: inode.gid as u32,
            perm: inode.mode & 0o7777,
        })
    }

    /// Changes the permission bits and/or the owner (`chmod`, `chown`).
    pub fn set_attr(
        &mut self,
        ino: u32,
        perm: Option<u16>,
        owner: Option<(u32, u32)>,
    ) -> Result<(), Error> {
        let mut inode = self.read_inode(ino)?;
        if let Some(p) = perm {
            inode.mode = (inode.mode & 0xf000) | (p & 0o7777);
        }
        if let Some((uid, gid)) = owner {
            (inode.uid, inode.gid) = (uid as u16, gid as u16);
        }
        self.write_inode(ino, &inode)
    }

    // ---- allocation ----

    /// Takes the first clear bit of `bitmap`'s first `count` at or after `from`, else before it;
    /// whole bytes of set bits are skipped.
    /// The first clear bit of `bitmap` from `from` (wrapping), set; `base`: the bitmap is a
    /// block group's, whose block `base + i` is skipped while `held`.
    fn alloc_in_bitmap(
        &mut self,
        bitmap: u32,
        count: u32,
        from: u32,
        base: Option<u32>,
    ) -> Result<Option<u32>, Error> {
        let b = self.blocks.get(bitmap as u64)?;
        let count = count as usize;
        let from = (from as usize).min(count) & !7;
        for (lo, hi) in [(from, count), (0, from)] {
            let mut i = lo;
            while i < hi {
                if i % 8 == 0 && i + 8 <= hi && b[i / 8] == 0xff {
                    i += 8;
                    continue;
                }
                if b[i / 8] & (1 << (i % 8)) == 0
                    && !base.is_some_and(|base| self.held.contains(&(base + i as u32)))
                {
                    b[i / 8] |= 1 << (i % 8);
                    self.blocks.dirty(bitmap as u64);
                    return Ok(Some(i as u32));
                }
                i += 1;
            }
        }
        Ok(None)
    }

    fn free_in_bitmap(&mut self, bitmap: u32, i: u32) -> Result<(), Error> {
        let b = self.blocks.get(bitmap as u64)?;
        b[i as usize / 8] &= !(1 << (i % 8));
        self.blocks.dirty(bitmap as u64);
        Ok(())
    }

    /// A free block, zeroed, preferably in group `near`.
    fn alloc_block(&mut self, near: usize) -> Result<u32, Error> {
        let n = self.groups.len();
        for g in (near..n).chain(0..near) {
            if self.groups[g].free_blocks == 0 {
                continue;
            }
            let count = self
                .blocks_per_group
                .min(self.blocks_count - g as u32 * self.blocks_per_group);
            let (bitmap, hint) = (self.groups[g].block_bitmap, self.groups[g].block_hint);
            let base = Some(g as u32 * self.blocks_per_group);
            if let Some(i) = self.alloc_in_bitmap(bitmap, count, hint, base)? {
                self.groups[g].block_hint = i + 1;
                self.groups[g].free_blocks -= 1;
                self.free_blocks -= 1;
                self.meta_dirty = true;
                let block = g as u32 * self.blocks_per_group + i;
                self.blocks.get(block as u64)?.fill(0);
                self.blocks.dirty(block as u64);
                return Ok(block);
            }
        }
        Err(Error::NoSpace)
    }

    fn free_block(&mut self, block: u32) -> Result<(), Error> {
        let g = (block / self.blocks_per_group) as usize;
        let i = block % self.blocks_per_group;
        self.free_in_bitmap(self.groups[g].block_bitmap, i)?;
        if self.journaled {
            self.held.insert(block);
        }
        self.groups[g].block_hint = self.groups[g].block_hint.min(i);
        self.groups[g].free_blocks += 1;
        self.free_blocks += 1;
        self.meta_dirty = true;
        Ok(())
    }

    fn alloc_inode(&mut self, near: u32, dir: bool) -> Result<u32, Error> {
        let n = self.groups.len();
        let near = ((near - 1) / self.inodes_per_group) as usize;
        for g in (near..n).chain(0..near) {
            if self.groups[g].free_inodes == 0 {
                continue;
            }
            if let Some(i) =
                self.alloc_in_bitmap(self.groups[g].inode_bitmap, self.inodes_per_group, 0, None)?
            {
                self.groups[g].free_inodes -= 1;
                self.free_inodes -= 1;
                if dir {
                    self.groups[g].used_dirs += 1;
                }
                self.meta_dirty = true;
                return Ok(g as u32 * self.inodes_per_group + i + 1);
            }
        }
        Err(Error::NoSpace)
    }

    fn free_inode(&mut self, ino: u32, dir: bool) -> Result<(), Error> {
        let g = ((ino - 1) / self.inodes_per_group) as usize;
        let i = (ino - 1) % self.inodes_per_group;
        self.free_in_bitmap(self.groups[g].inode_bitmap, i)?;
        self.groups[g].free_inodes += 1;
        self.free_inodes += 1;
        if dir {
            self.groups[g].used_dirs -= 1;
        }
        self.meta_dirty = true;
        Ok(())
    }

    // ---- block mapping ----

    /// The block holding logical block `lblock` of the file; 0 if a hole. With `alloc`, holes
    /// (and missing indirect blocks) are allocated.
    fn bmap(
        &mut self,
        ino: u32,
        inode: &mut Inode,
        lblock: u64,
        alloc: bool,
    ) -> Result<u32, Error> {
        let group = ((ino - 1) / self.inodes_per_group) as usize;
        // (slot in i_block, levels of indirection, index path)
        let (slot, path): (usize, [u64; 3]) = if lblock < DIRECT as u64 {
            (lblock as usize, [0; 3])
        } else if lblock < DIRECT as u64 + PER_BLOCK {
            (DIRECT, [lblock - DIRECT as u64, 0, 0])
        } else if lblock < DIRECT as u64 + PER_BLOCK + PER_BLOCK * PER_BLOCK {
            let i = lblock - DIRECT as u64 - PER_BLOCK;
            (DIRECT + 1, [i / PER_BLOCK, i % PER_BLOCK, 0])
        } else {
            let i = lblock - DIRECT as u64 - PER_BLOCK - PER_BLOCK * PER_BLOCK;
            if i >= PER_BLOCK * PER_BLOCK * PER_BLOCK {
                return Err(Error::TooLarge);
            }
            (
                DIRECT + 2,
                [
                    i / (PER_BLOCK * PER_BLOCK),
                    i / PER_BLOCK % PER_BLOCK,
                    i % PER_BLOCK,
                ],
            )
        };
        let levels = slot.saturating_sub(DIRECT - 1);
        let mut block = inode.block[slot];
        if block == 0 {
            if !alloc {
                return Ok(0);
            }
            block = self.alloc_block(group)?;
            inode.block[slot] = block;
            inode.sectors += (BLOCK / 512) as u32;
        }
        for &index in path.iter().take(levels) {
            let at = index as usize * 4;
            let b = self.blocks.get(block as u64)?;
            let mut next = u32_at(b, at);
            if next == 0 {
                if !alloc {
                    return Ok(0);
                }
                next = self.alloc_block(group)?;
                let b = self.blocks.get(block as u64)?;
                put32(b, at, next);
                self.blocks.dirty(block as u64);
                inode.sectors += (BLOCK / 512) as u32;
            }
            block = next;
        }
        Ok(block)
    }

    // ---- files ----

    /// Reads from byte `pos` of the file into `buf`; returns the bytes read (0 at the end).
    pub fn read(&mut self, ino: u32, pos: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let mut inode = self.read_inode(ino)?;
        file_only(&inode)?;
        let mut done = 0;
        while done < buf.len() && pos + (done as u64) < inode.size {
            let at = pos + done as u64;
            let in_block = (at % BLOCK as u64) as usize;
            let n = (BLOCK - in_block)
                .min(buf.len() - done)
                .min((inode.size - at) as usize);
            let block = self.bmap(ino, &mut inode, at / BLOCK as u64, false)?;
            if block == 0 {
                buf[done..done + n].fill(0);
            } else {
                let b = self.blocks.get(block as u64)?;
                buf[done..done + n].copy_from_slice(&b[in_block..in_block + n]);
            }
            done += n;
        }
        Ok(done)
    }

    /// Writes `data` at byte `pos`, growing the file; `now` becomes its modification time.
    pub fn write(&mut self, ino: u32, pos: u64, data: &[u8], now: u32) -> Result<usize, Error> {
        let mut inode = self.read_inode(ino)?;
        file_only(&inode)?;
        let mut done = 0;
        let result = (|| {
            while done < data.len() {
                let at = pos + done as u64;
                let in_block = (at % BLOCK as u64) as usize;
                let n = (BLOCK - in_block).min(data.len() - done);
                let block = self.bmap(ino, &mut inode, at / BLOCK as u64, true)?;
                let b = self.blocks.get(block as u64)?;
                b[in_block..in_block + n].copy_from_slice(&data[done..done + n]);
                self.blocks.dirty_data(block as u64);
                done += n;
            }
            Ok(())
        })();
        inode.size = inode.size.max(pos + done as u64);
        inode.touch(now);
        self.write_inode(ino, &inode)?;
        result.map(|()| done)
    }

    /// Sets the file's size to `size` (any size, was 0 only): blocks past it are
    /// freed; growing leaves a hole that reads as zeros.
    pub fn truncate(&mut self, ino: u32, size: u64, now: u32) -> Result<(), Error> {
        let mut inode = self.read_inode(ino)?;
        file_only(&inode)?;
        let max =
            (DIRECT as u64 + PER_BLOCK + PER_BLOCK * PER_BLOCK + PER_BLOCK.pow(3)) * BLOCK as u64;
        if size > max {
            return Err(Error::TooLarge);
        }
        if size < inode.size {
            // Blocks from `keep` on go; the rest of the last kept block becomes zeros, so
            // that growing again later reads zeros there.
            let keep = size.div_ceil(BLOCK as u64);
            let mut freed = 0;
            for slot in 0..15 {
                let block = inode.block[slot];
                if block == 0 {
                    continue;
                }
                let (base, level) = match slot {
                    s if s < DIRECT => (s as u64, 0),
                    12 => (DIRECT as u64, 1),
                    13 => (DIRECT as u64 + PER_BLOCK, 2),
                    _ => (DIRECT as u64 + PER_BLOCK + PER_BLOCK * PER_BLOCK, 3),
                };
                if self.trim(block, level, base, keep, &mut freed)? {
                    inode.block[slot] = 0;
                }
            }
            inode.sectors = inode.sectors.saturating_sub(freed * (BLOCK / 512) as u32);
            let tail = (size % BLOCK as u64) as usize;
            if tail != 0 {
                let block = self.bmap(ino, &mut inode, size / BLOCK as u64, false)?;
                if block != 0 {
                    self.blocks.get(block as u64)?[tail..].fill(0);
                    self.blocks.dirty_data(block as u64);
                }
            }
        }
        inode.size = size;
        inode.touch(now);
        self.write_inode(ino, &inode)
    }

    /// Frees what lies at logical blocks `keep` and after below `block` (an indirect block of
    /// `level`, or a data block at level 0, whose first logical block is `base`); true if
    /// `block` itself was freed. `freed` counts the blocks given back.
    fn trim(
        &mut self,
        block: u32,
        level: u32,
        base: u64,
        keep: u64,
        freed: &mut u32,
    ) -> Result<bool, Error> {
        if base >= keep {
            *freed += self.free_level(block, level as usize)?;
            return Ok(true);
        }
        if level == 0 {
            return Ok(false);
        }
        let span = PER_BLOCK.pow(level - 1);
        for i in 0..PER_BLOCK {
            let child_base = base + i * span;
            if child_base + span <= keep {
                continue;
            }
            let child = u32_at(self.blocks.get(block as u64)?, i as usize * 4);
            if child != 0 && self.trim(child, level - 1, child_base, keep, freed)? {
                put32(self.blocks.get(block as u64)?, i as usize * 4, 0);
                self.blocks.dirty(block as u64);
            }
        }
        Ok(false)
    }

    /// Sets the access and/or modification time (seconds, nanoseconds; WASI's
    /// `filestat_set_times`). An inode without room for nanoseconds is given it.
    pub fn set_times(
        &mut self,
        ino: u32,
        atime: Option<(u32, u32)>,
        mtime: Option<(u32, u32)>,
    ) -> Result<(), Error> {
        let mut inode = self.read_inode(ino)?;
        if self.inode_size > 128 && inode.extra < EXTRA_TIMES {
            // Fields past the old extra size are zero in inodes made here and by mke2fs.
            inode.extra = EXTRA_DEFAULT.min((self.inode_size - 128) as u16);
        }
        let room = inode.extra >= EXTRA_TIMES;
        if let Some((s, ns)) = atime {
            (inode.atime, inode.atime_ns) = (s, if room { ns.min(999_999_999) } else { 0 });
        }
        if let Some((s, ns)) = mtime {
            (inode.mtime, inode.mtime_ns) = (s, if room { ns.min(999_999_999) } else { 0 });
        }
        self.write_inode(ino, &inode)
    }

    /// Frees all data and indirect blocks of an inode.
    fn free_tree(&mut self, inode: &Inode) -> Result<(), Error> {
        if inode.fast_symlink() {
            return Ok(());
        }
        for (slot, &block) in inode.block.iter().enumerate() {
            if block != 0 {
                self.free_level(block, slot.saturating_sub(DIRECT - 1))?;
            }
        }
        Ok(())
    }

    /// Frees `block` and, below an indirect one, its children; the number of blocks freed.
    fn free_level(&mut self, block: u32, level: usize) -> Result<u32, Error> {
        let mut freed = 1;
        if level > 0 {
            for i in 0..PER_BLOCK as usize {
                let child = u32_at(self.blocks.get(block as u64)?, i * 4);
                if child != 0 {
                    freed += self.free_level(child, level - 1)?;
                }
            }
        }
        self.free_block(block)?;
        Ok(freed)
    }

    // ---- directories ----

    /// Walks the entries of directory `ino` from byte `pos`; `None` at the end. Returns the
    /// entry (empty slots are skipped) and the position of the next one.
    pub fn readdir(&mut self, ino: u32, mut pos: u64) -> Result<Option<(Entry, u64)>, Error> {
        let mut inode = self.read_inode(ino)?;
        if inode.kind() != Kind::Dir {
            return Err(Error::NotDir);
        }
        while pos < inode.size {
            let block = self.bmap(ino, &mut inode, pos / BLOCK as u64, false)?;
            if block == 0 {
                return Err(Error::Corrupt);
            }
            let at = (pos % BLOCK as u64) as usize;
            let b = self.blocks.get(block as u64)?;
            let (entry_ino, rec_len) = (u32_at(b, at), u16_at(b, at + 4) as usize);
            if rec_len < 8 || at + rec_len > BLOCK {
                return Err(Error::Corrupt);
            }
            let name_len = b[at + 6] as usize;
            let kind = match b[at + 7] {
                1 => Kind::File,
                2 => Kind::Dir,
                7 => Kind::Symlink,
                _ => Kind::Other,
            };
            let name = String::from_utf8_lossy(&b[at + 8..at + 8 + name_len]).into_owned();
            pos += rec_len as u64;
            if entry_ino != 0 {
                return Ok(Some((
                    Entry {
                        ino: entry_ino,
                        kind,
                        name,
                    },
                    pos,
                )));
            }
        }
        Ok(None)
    }

    /// The inode of `name` in directory `dir`. Compares names in place: no allocation, so a
    /// lookup in a large cached directory stays cheap.
    pub fn lookup(&mut self, dir: u32, name: &str) -> Result<u32, Error> {
        let mut inode = self.read_inode(dir)?;
        if inode.kind() != Kind::Dir {
            return Err(Error::NotDir);
        }
        let want = name.as_bytes();
        for lb in 0..inode.size / BLOCK as u64 {
            let block = self.bmap(dir, &mut inode, lb, false)?;
            if block == 0 {
                return Err(Error::Corrupt);
            }
            let b = self.blocks.get(block as u64)?;
            let mut at = 0;
            while at + 8 <= BLOCK {
                let (ino, rec_len) = (u32_at(b, at), u16_at(b, at + 4) as usize);
                if rec_len < 8 || at + rec_len > BLOCK {
                    return Err(Error::Corrupt);
                }
                let len = b[at + 6] as usize;
                if ino != 0 && len == want.len() && &b[at + 8..at + 8 + len] == want {
                    return Ok(ino);
                }
                at += rec_len;
            }
        }
        Err(Error::NotFound)
    }

    /// The inode at absolute `path` (`/`-separated; `.` and `..` resolve through the entries).
    pub fn resolve(&mut self, path: &str) -> Result<u32, Error> {
        let mut ino = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            ino = self.lookup(ino, part)?;
        }
        Ok(ino)
    }

    /// Adds `name -> ino` to directory `dir`. The first slot big enough is used, else a new
    /// block is appended.
    fn add_entry(
        &mut self,
        dir: u32,
        name: &str,
        ino: u32,
        kind: Kind,
        now: u32,
    ) -> Result<(), Error> {
        if name.len() > NAME_MAX || name.is_empty() {
            return Err(Error::NameTooLong);
        }
        let need = (8 + name.len() + 3) & !3;
        let ftype = match kind {
            Kind::File => 1,
            Kind::Dir => 2,
            Kind::Symlink => 7,
            Kind::Other => 0,
        };
        let mut inode = self.read_inode(dir)?;
        let nblocks = inode.size / BLOCK as u64;
        for lb in 0..nblocks {
            let block = self.bmap(dir, &mut inode, lb, false)?;
            if block == 0 {
                return Err(Error::Corrupt);
            }
            let mut at = 0;
            while at < BLOCK {
                let b = self.blocks.get(block as u64)?;
                let (e_ino, rec_len) = (u32_at(b, at), u16_at(b, at + 4) as usize);
                if rec_len < 8 || at + rec_len > BLOCK {
                    return Err(Error::Corrupt);
                }
                let used = if e_ino == 0 {
                    0
                } else {
                    (8 + b[at + 6] as usize + 3) & !3
                };
                if rec_len - used >= need {
                    // Split this record: the new entry takes the slack.
                    let new_at = at + used;
                    if used != 0 {
                        put16(b, at + 4, used as u16);
                    }
                    let b = &mut b[new_at..];
                    put32(b, 0, ino);
                    put16(b, 4, (rec_len - used) as u16);
                    b[6] = name.len() as u8;
                    b[7] = ftype;
                    b[8..8 + name.len()].copy_from_slice(name.as_bytes());
                    self.blocks.dirty(block as u64);
                    inode.touch(now);
                    return self.write_inode(dir, &inode);
                }
                at += rec_len;
            }
        }
        // A new block, one entry spanning it.
        let block = self.bmap(dir, &mut inode, nblocks, true)?;
        let b = self.blocks.get(block as u64)?;
        put32(b, 0, ino);
        put16(b, 4, BLOCK as u16);
        b[6] = name.len() as u8;
        b[7] = ftype;
        b[8..8 + name.len()].copy_from_slice(name.as_bytes());
        self.blocks.dirty(block as u64);
        inode.size += BLOCK as u64;
        inode.touch(now);
        self.write_inode(dir, &inode)
    }

    /// Removes `name` from directory `dir`; returns its inode.
    fn remove_entry(&mut self, dir: u32, name: &str, now: u32) -> Result<u32, Error> {
        let mut inode = self.read_inode(dir)?;
        let nblocks = inode.size / BLOCK as u64;
        for lb in 0..nblocks {
            let block = self.bmap(dir, &mut inode, lb, false)?;
            let (mut at, mut prev) = (0, None);
            while at < BLOCK {
                let b = self.blocks.get(block as u64)?;
                let (e_ino, rec_len) = (u32_at(b, at), u16_at(b, at + 4) as usize);
                if rec_len < 8 || at + rec_len > BLOCK {
                    return Err(Error::Corrupt);
                }
                let name_len = b[at + 6] as usize;
                if e_ino != 0 && &b[at + 8..at + 8 + name_len] == name.as_bytes() {
                    match prev {
                        // Merge into the previous record.
                        Some(p) => {
                            let prev_len = u16_at(b, p + 4) as usize;
                            put16(b, p + 4, (prev_len + rec_len) as u16);
                        }
                        // First record of the block: just mark it free.
                        None => put32(b, at, 0),
                    }
                    self.blocks.dirty(block as u64);
                    inode.touch(now);
                    self.write_inode(dir, &inode)?;
                    return Ok(e_ino);
                }
                prev = Some(at);
                at += rec_len;
            }
        }
        Err(Error::NotFound)
    }

    fn dir_is_empty(&mut self, ino: u32) -> Result<bool, Error> {
        let mut pos = 0;
        while let Some((e, next)) = self.readdir(ino, pos)? {
            if e.name != "." && e.name != ".." {
                return Ok(false);
            }
            pos = next;
        }
        Ok(true)
    }

    fn check_dir(&mut self, dir: u32) -> Result<(), Error> {
        if self.read_inode(dir)?.kind() != Kind::Dir {
            return Err(Error::NotDir);
        }
        Ok(())
    }

    /// Creates an empty regular file `name` in `dir`; returns its inode.
    pub fn create(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error> {
        self.check_dir(dir)?;
        if self.lookup(dir, name).is_ok() {
            return Err(Error::Exists);
        }
        let ino = self.alloc_inode(dir, false)?;
        self.new_inode(ino, 0x8000, owner, now)?;
        let mut inode = self.read_inode(ino)?;
        inode.links = 1;
        self.write_inode(ino, &inode)?;
        self.add_entry(dir, name, ino, Kind::File, now)?;
        Ok(ino)
    }

    pub fn mkdir(&mut self, dir: u32, name: &str, owner: Owner, now: u32) -> Result<u32, Error> {
        self.check_dir(dir)?;
        if self.lookup(dir, name).is_ok() {
            return Err(Error::Exists);
        }
        let ino = self.alloc_inode(dir, true)?;
        self.new_inode(ino, 0x4000, owner, now)?;
        let mut inode = self.read_inode(ino)?;
        inode.links = 2;
        self.write_inode(ino, &inode)?;
        self.add_entry(ino, ".", ino, Kind::Dir, now)?;
        self.add_entry(ino, "..", dir, Kind::Dir, now)?;
        self.add_entry(dir, name, ino, Kind::Dir, now)?;
        let mut parent = self.read_inode(dir)?;
        parent.links += 1;
        self.write_inode(dir, &parent)?;
        Ok(ino)
    }

    /// Creates symbolic link `name` in `dir` holding `target` (ADR-41: nothing here follows
    /// one). Under 60 bytes the target lies in the inode itself, as Linux keeps it.
    pub fn symlink(
        &mut self,
        dir: u32,
        name: &str,
        target: &str,
        owner: Owner,
        now: u32,
    ) -> Result<u32, Error> {
        self.check_dir(dir)?;
        if target.is_empty() || target.len() > SYMLINK_MAX {
            return Err(Error::NameTooLong);
        }
        if self.lookup(dir, name).is_ok() {
            return Err(Error::Exists);
        }
        let ino = self.alloc_inode(dir, false)?;
        self.new_inode(ino, 0xa000, owner, now)?;
        let mut inode = self.read_inode(ino)?;
        inode.links = 1;
        inode.size = target.len() as u64;
        let bytes = target.as_bytes();
        if bytes.len() < 60 {
            let mut raw = [0u8; 60];
            raw[..bytes.len()].copy_from_slice(bytes);
            for (p, w) in inode.block.iter_mut().zip(raw.chunks(4)) {
                *p = u32_at(w, 0);
            }
        } else {
            let group = ((ino - 1) / self.inodes_per_group) as usize;
            let block = match self.alloc_block(group) {
                Ok(b) => b,
                Err(e) => {
                    inode.links = 0;
                    self.write_inode(ino, &inode)?;
                    self.release(ino, now)?;
                    return Err(e);
                }
            };
            self.blocks.get(block as u64)?[..bytes.len()].copy_from_slice(bytes);
            self.blocks.dirty(block as u64);
            inode.block[0] = block;
            inode.sectors = (BLOCK / 512) as u32;
        }
        self.write_inode(ino, &inode)?;
        if let Err(e) = self.add_entry(dir, name, ino, Kind::Symlink, now) {
            // Nothing points at it: give its inode (and block) back.
            inode.links = 0;
            self.write_inode(ino, &inode)?;
            self.release(ino, now)?;
            return Err(e);
        }
        Ok(ino)
    }

    /// The target of symbolic link `ino` (`Invalid` if it is not one).
    pub fn readlink(&mut self, ino: u32) -> Result<String, Error> {
        let inode = self.read_inode(ino)?;
        if inode.kind() != Kind::Symlink {
            return Err(Error::Invalid);
        }
        let len = inode.size as usize;
        if len > SYMLINK_MAX || (inode.fast_symlink() && len >= 60) {
            return Err(Error::Corrupt);
        }
        let bytes = if inode.fast_symlink() {
            let mut raw = [0u8; 60];
            for (w, p) in raw.chunks_mut(4).zip(inode.block) {
                w.copy_from_slice(&p.to_le_bytes());
            }
            raw[..len].to_vec()
        } else {
            if inode.block[0] == 0 {
                return Err(Error::Corrupt);
            }
            self.blocks.get(inode.block[0] as u64)?[..len].to_vec()
        };
        String::from_utf8(bytes).map_err(|_| Error::Corrupt)
    }

    /// Adds `name` in `dir` for inode `ino` (a hard link). Directories have one name only
    /// (`IsDir`); a symbolic link is linked itself, never what it names.
    pub fn link(&mut self, dir: u32, name: &str, ino: u32, now: u32) -> Result<(), Error> {
        self.check_dir(dir)?;
        let mut inode = self.read_inode(ino)?;
        if inode.kind() == Kind::Dir {
            return Err(Error::IsDir);
        }
        if inode.links == 0 {
            return Err(Error::NotFound); // removed, held open only
        }
        if self.lookup(dir, name).is_ok() {
            return Err(Error::Exists);
        }
        // shortcut: EMLINK reported as NoSpace (no Status for it); 65,000 names is far off.
        if inode.links >= LINK_MAX {
            return Err(Error::NoSpace);
        }
        // The entry first: if the directory cannot grow, the count stays right.
        self.add_entry(dir, name, ino, inode.kind(), now)?;
        inode.links += 1;
        self.write_inode(ino, &inode)
    }

    /// Removes file `name` from `dir`; its blocks are freed when no link is left.
    pub fn unlink(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error> {
        let ino = self.unlink_keep(dir, name, now)?;
        self.release(ino, now)
    }

    /// Removes file `name` from `dir` but keeps its inode and blocks: the file is still open
    ///. `release` frees them once nothing holds it; its inode number.
    pub fn unlink_keep(&mut self, dir: u32, name: &str, now: u32) -> Result<u32, Error> {
        let ino = self.lookup(dir, name)?;
        let mut inode = self.read_inode(ino)?;
        if inode.kind() == Kind::Dir {
            return Err(Error::IsDir);
        }
        self.remove_entry(dir, name, now)?;
        inode.links = inode.links.saturating_sub(1);
        self.write_inode(ino, &inode)?;
        Ok(ino)
    }

    /// Frees file `ino`, its blocks and its inode, if no link to it is left.
    pub fn release(&mut self, ino: u32, now: u32) -> Result<(), Error> {
        let mut inode = self.read_inode(ino)?;
        if inode.links != 0 {
            return Ok(());
        }
        self.free_tree(&inode)?;
        inode.block = [0; 15];
        inode.sectors = 0;
        inode.size = 0;
        self.set_dtime(ino, now)?;
        self.free_inode(ino, false)?;
        self.write_inode(ino, &inode)
    }

    pub fn rmdir(&mut self, dir: u32, name: &str, now: u32) -> Result<(), Error> {
        if name == "." || name == ".." {
            return Err(Error::NotEmpty);
        }
        let ino = self.lookup(dir, name)?;
        let mut inode = self.read_inode(ino)?;
        if inode.kind() != Kind::Dir {
            return Err(Error::NotDir);
        }
        if !self.dir_is_empty(ino)? {
            return Err(Error::NotEmpty);
        }
        self.remove_entry(dir, name, now)?;
        self.free_tree(&inode)?;
        inode.block = [0; 15];
        inode.sectors = 0;
        inode.size = 0;
        inode.links = 0;
        self.write_inode(ino, &inode)?;
        self.set_dtime(ino, now)?;
        self.free_inode(ino, true)?;
        let mut parent = self.read_inode(dir)?;
        parent.links = parent.links.saturating_sub(1);
        self.write_inode(dir, &parent)
    }

    fn set_dtime(&mut self, ino: u32, now: u32) -> Result<(), Error> {
        let (block, at) = self.inode_at(ino)?;
        let b = self.blocks.get(block)?;
        put32(b, at + 20, now);
        self.blocks.dirty(block);
        Ok(())
    }

    /// Moves `name` in `dir` to `new_name` in `new_dir`, replacing a file of that name.
    pub fn rename(
        &mut self,
        dir: u32,
        name: &str,
        new_dir: u32,
        new_name: &str,
        now: u32,
    ) -> Result<(), Error> {
        self.check_dir(new_dir)?;
        let ino = self.lookup(dir, name)?;
        let kind = self.read_inode(ino)?.kind();
        if dir == new_dir && name == new_name {
            return Ok(());
        }
        if kind == Kind::Dir && dir != new_dir {
            let mut up = new_dir;
            while up != ROOT {
                if up == ino {
                    return Err(Error::Invalid);
                }
                up = self.lookup(up, "..")?;
            }
        }
        // What is there already goes as POSIX's rename says (WASI `path_rename`):
        // a file replaces a file, a directory an empty directory.
        match self.lookup(new_dir, new_name) {
            Ok(old) if old == ino => return Ok(()),
            Ok(old) => match (kind, self.read_inode(old)?.kind()) {
                (Kind::Dir, Kind::Dir) => self.rmdir(new_dir, new_name, now)?,
                (Kind::Dir, _) => return Err(Error::NotDir),
                (_, Kind::Dir) => return Err(Error::IsDir),
                _ => self.unlink(new_dir, new_name, now)?,
            },
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        self.add_entry(new_dir, new_name, ino, kind, now)?;
        self.remove_entry(dir, name, now)?;
        if kind == Kind::Dir && dir != new_dir {
            // `..` and the parents' link counts follow the directory.
            self.remove_entry(ino, "..", now)?;
            self.add_entry(ino, "..", new_dir, Kind::Dir, now)?;
            let mut old = self.read_inode(dir)?;
            old.links = old.links.saturating_sub(1);
            self.write_inode(dir, &old)?;
            let mut new = self.read_inode(new_dir)?;
            new.links += 1;
            self.write_inode(new_dir, &new)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
