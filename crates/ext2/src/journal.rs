//! An ext3 journal (ADR-52), in the JBD2 format `mke2fs -t ext3` makes and `e2fsck`
//! and Linux replay: metadata journaled, file data written before it (ordered mode).
//!
//! seOS keeps at most one transaction in the journal: each one is written whole at the start of
//! the journal, committed, written home and checkpointed (the journal marked empty) before the
//! next. Replay therefore finds at most what one flush left, and needs no revoke records. A
//! journal Linux left (several transactions, wrapped) is replayed too.
//!
//! On-disk fields are big-endian. Journal superblock: magic, block type 4 (version 2),
//! sequence; block size, length, first log block; next sequence, start (0: empty). A
//! descriptor (type 1) lists the home blocks of the copies that follow it, each tag 8 bytes
//! (block, checksum, flags) without the 64-bit and checksum features; the first tag carries the
//! journal's UUID after it. A commit block (type 2) ends a transaction.

use alloc::vec::Vec;

use crate::{BLOCK, Error};

pub const MAGIC: u32 = 0xc03b_3998;

/// Blocks to write home (block, contents), and the next sequence number.
pub type Replay = (Vec<(u64, Vec<u8>)>, u32);
const DESCRIPTOR: u32 = 1;
const COMMIT: u32 = 2;
const SUPERBLOCK_V2: u32 = 4;
const ESCAPE: u16 = 1;
const SAME_UUID: u16 = 2;
const LAST_TAG: u16 = 8;
/// Bytes of a tag (no 64-bit, no checksums).
const TAG: usize = 8;
/// The journal features seOS writes and reads: none.
const KNOWN_INCOMPAT: u32 = 0;

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn put_be32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn put_be16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_be_bytes());
}

fn header(b: &mut [u8], kind: u32, sequence: u32) {
    put_be32(b, 0, MAGIC);
    put_be32(b, 4, kind);
    put_be32(b, 8, sequence);
}

/// The journal: where each of its blocks is on the disk, and its superblock.
#[derive(Clone)]
pub struct Journal {
    /// Disk block of journal block `i` (the journal inode's blocks, in order).
    pub map: Vec<u64>,
    /// The journal superblock as read (written back with `start` and `sequence` changed).
    sb: Vec<u8>,
    first: u32,
    pub sequence: u32,
    pub start: u32,
}

/// One transaction to write: copies of `homes[i]` go to `copies[i]` (escaped if `escape[i]`:
/// the copy's first 4 bytes zeroed); `descriptors` and `commit` are blocks the caller writes as
/// given. Order: descriptors, copies and `live` (the superblock pointing at the transaction);
/// wait; `commit`; wait; the homes; wait; `empty` (the superblock of an empty journal).
pub struct Plan {
    pub descriptors: Vec<(u64, Vec<u8>)>,
    pub copies: Vec<u64>,
    pub escape: Vec<bool>,
    pub live: (u64, Vec<u8>),
    pub commit: (u64, Vec<u8>),
    pub empty: (u64, Vec<u8>),
}

impl Journal {
    /// The journal whose blocks are at `map` (journal block 0, the superblock, first).
    pub fn open(map: Vec<u64>, sb: &[u8]) -> Result<Journal, Error> {
        if map.len() < 4
            || be32(sb, 0) != MAGIC
            || be32(sb, 4) != SUPERBLOCK_V2
            || be32(sb, 12) as usize != BLOCK
            || be32(sb, 0x28) & !KNOWN_INCOMPAT != 0
        {
            return Err(Error::Corrupt);
        }
        let (len, first) = (be32(sb, 0x10) as usize, be32(sb, 0x14));
        if len > map.len() || first == 0 || first as usize >= len {
            return Err(Error::Corrupt);
        }
        let mut map = map;
        map.truncate(len);
        Ok(Journal {
            sb: sb[..BLOCK].to_vec(),
            first,
            sequence: be32(sb, 0x18),
            start: be32(sb, 0x1c),
            map,
        })
    }

    /// Journal block after `i`, wrapping to `first`.
    fn next(&self, i: usize) -> usize {
        if i + 1 >= self.map.len() {
            self.first as usize
        } else {
            i + 1
        }
    }

    /// Committed transactions not yet written home (a crash after a commit): each home block
    /// and its contents, in the order to write them. `read(disk block)` reads the disk. Also
    /// the next sequence number.
    pub fn pending(
        &self,
        read: &mut dyn FnMut(u64) -> Result<Vec<u8>, Error>,
    ) -> Result<Replay, Error> {
        let mut out = Vec::new();
        if self.start == 0 {
            return Ok((out, self.sequence));
        }
        let (mut at, mut sequence) = (self.start as usize, self.sequence);
        if at >= self.map.len() || at < self.first as usize {
            return Err(Error::Corrupt);
        }
        // Each transaction: descriptors and their copies, then the commit. One that stops
        // short of its commit (the crash came before it) is not replayed, nor any after it.
        'transactions: loop {
            let mut blocks: Vec<(u64, Vec<u8>)> = Vec::new();
            let mut seen = 0;
            loop {
                if seen > self.map.len() {
                    break 'transactions; // no commit anywhere: garbage
                }
                let b = read(self.map[at])?;
                if be32(&b, 0) != MAGIC || be32(&b, 8) != sequence {
                    break 'transactions;
                }
                at = self.next(at);
                seen += 1;
                match be32(&b, 4) {
                    DESCRIPTOR => {
                        let mut off = 12;
                        loop {
                            if off + TAG > BLOCK {
                                break;
                            }
                            let (home, flags) = (be32(&b, off) as u64, be16(&b, off + 6));
                            off += TAG;
                            if flags & SAME_UUID == 0 {
                                off += 16;
                            }
                            let mut copy = read(self.map[at])?;
                            at = self.next(at);
                            seen += 1;
                            if flags & ESCAPE != 0 {
                                put_be32(&mut copy, 0, MAGIC);
                            }
                            blocks.push((home, copy));
                            if flags & LAST_TAG != 0 {
                                break;
                            }
                        }
                    }
                    COMMIT => {
                        out.extend(blocks);
                        sequence = sequence.wrapping_add(1);
                        continue 'transactions;
                    }
                    _ => break 'transactions, // a revoke block: not written by seOS
                }
            }
        }
        Ok((out, sequence))
    }

    /// The superblock with `start` and the next `sequence`.
    fn superblock(&self, start: u32, sequence: u32) -> (u64, Vec<u8>) {
        let mut sb = self.sb.clone();
        put_be32(&mut sb, 0x18, sequence);
        put_be32(&mut sb, 0x1c, start);
        (self.map[0], sb)
    }

    /// After a replay written home: the journal empty, its next sequence `sequence`.
    pub fn emptied(&mut self, sequence: u32) -> (u64, Vec<u8>) {
        (self.sequence, self.start) = (sequence, 0);
        self.superblock(0, sequence)
    }

    /// Blocks a transaction of `n` home blocks takes in the journal.
    pub fn blocks_for(n: usize) -> usize {
        let per = (BLOCK - 12 - 16) / TAG;
        n + n.div_ceil(per).max(1) + 1
    }

    /// Whether `n` home blocks fit in one transaction.
    pub fn fits(&self, n: usize) -> bool {
        Self::blocks_for(n) < self.map.len() - self.first as usize
    }

    /// The plan of a transaction for `homes` (at least one, `fits`), whose current contents
    /// start with the big-endian word `first_word(i)` (escaped if it is the journal's magic).
    /// The journal is empty (seOS checkpoints each transaction) so it starts at `first`.
    pub fn plan(&mut self, homes: &[u64], first_word: &mut dyn FnMut(usize) -> u32) -> Plan {
        let sequence = self.sequence;
        let uuid: [u8; 16] = self.sb[0x30..0x40].try_into().unwrap();
        let mut at = self.first as usize;
        let mut descriptors = Vec::new();
        let (mut copies, mut escape) = (Vec::new(), Vec::new());
        let mut k = 0;
        while k < homes.len() {
            let mut d = alloc::vec![0u8; BLOCK];
            header(&mut d, DESCRIPTOR, sequence);
            let d_at = at;
            at += 1;
            let mut off = 12;
            let mut last = 12;
            let mut first_tag = true;
            while k < homes.len() && off + TAG + if first_tag { 16 } else { 0 } <= BLOCK {
                let esc = first_word(k) == MAGIC;
                put_be32(&mut d, off, homes[k] as u32);
                let flags = if first_tag { 0 } else { SAME_UUID } | if esc { ESCAPE } else { 0 };
                put_be16(&mut d, off + 6, flags);
                last = off;
                off += TAG;
                if first_tag {
                    d[off..off + 16].copy_from_slice(&uuid);
                    off += 16;
                    first_tag = false;
                }
                copies.push(self.map[at]);
                escape.push(esc);
                at += 1;
                k += 1;
            }
            if off > 12 {
                let f = be16(&d, last + 6);
                put_be16(&mut d, last + 6, f | LAST_TAG);
            }
            descriptors.push((self.map[d_at], d));
        }
        let mut c = alloc::vec![0u8; BLOCK];
        header(&mut c, COMMIT, sequence);
        let commit = (self.map[at], c);
        let live = self.superblock(self.first, sequence);
        self.sequence = sequence.wrapping_add(1);
        let empty = self.superblock(0, self.sequence);
        Plan {
            descriptors,
            copies,
            escape,
            live,
            commit,
            empty,
        }
    }
}
