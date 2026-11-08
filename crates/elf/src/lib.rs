//! Just enough ELF64 to load static aarch64 executables: the entry point and the `PT_LOAD`
//! segments. Every offset and size is checked, so a malformed file is an error, never a panic
//! (programs come from disk on).
#![no_std]

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Not a little-endian ELF64 executable for aarch64.
    NotSupported,
    /// A header or segment points outside the file, or is inconsistent.
    Malformed,
}

pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

pub struct Segment<'a> {
    pub vaddr: usize,
    pub mem_size: usize,
    /// File contents; the rest of `mem_size` is zero.
    pub data: &'a [u8],
    pub flags: u32,
}

pub struct Elf<'a> {
    pub entry: usize,
    file: &'a [u8],
    phoff: usize,
    phnum: usize,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?) as usize)
}

const PT_LOAD: u32 = 1;
const PHENT_SIZE: usize = 56;

impl<'a> Elf<'a> {
    pub fn parse(file: &'a [u8]) -> Result<Self, Error> {
        // e_ident: magic, ELFCLASS64, ELFDATA2LSB; e_type ET_EXEC; e_machine EM_AARCH64.
        let ident_ok = file.get(..6) == Some(b"\x7fELF\x02\x01");
        if !ident_ok || u16_at(file, 16) != Some(2) || u16_at(file, 18) != Some(183) {
            return Err(Error::NotSupported);
        }
        let entry = u64_at(file, 24).ok_or(Error::Malformed)?;
        let phoff = u64_at(file, 32).ok_or(Error::Malformed)?;
        let phentsize = u16_at(file, 54).ok_or(Error::Malformed)? as usize;
        let phnum = u16_at(file, 56).ok_or(Error::Malformed)? as usize;
        let table_end = phnum
            .checked_mul(PHENT_SIZE)
            .and_then(|n| n.checked_add(phoff));
        if phentsize != PHENT_SIZE || table_end.is_none_or(|end| end > file.len()) {
            return Err(Error::Malformed);
        }
        Ok(Elf {
            entry,
            file,
            phoff,
            phnum,
        })
    }

    /// The loadable segments, in file order.
    pub fn segments(&self) -> impl Iterator<Item = Result<Segment<'a>, Error>> + '_ {
        (0..self.phnum).filter_map(move |i| {
            let ph = &self.file[self.phoff + i * PHENT_SIZE..][..PHENT_SIZE];
            (u32_at(ph, 0) == Some(PT_LOAD)).then(|| self.segment(ph))
        })
    }

    fn segment(&self, ph: &[u8]) -> Result<Segment<'a>, Error> {
        let field = |at| u64_at(ph, at).ok_or(Error::Malformed);
        let (offset, vaddr, file_size, mem_size) = (field(8)?, field(16)?, field(32)?, field(40)?);
        let data = offset
            .checked_add(file_size)
            .and_then(|end| self.file.get(offset..end))
            .ok_or(Error::Malformed)?;
        if file_size > mem_size || vaddr.checked_add(mem_size).is_none() {
            return Err(Error::Malformed);
        }
        Ok(Segment {
            vaddr,
            mem_size,
            data,
            flags: u32_at(ph, 4).ok_or(Error::Malformed)?,
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// A minimal ELF: header, then `(type, flags, offset, vaddr, filesz, memsz)` headers, then data.
    fn elf(segments: &[(u32, u32, u64, u64, u64, u64)], data: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
        f.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        f.extend_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
        f.extend_from_slice(&1u32.to_le_bytes());
        f.extend_from_slice(&0x20_1000u64.to_le_bytes()); // entry
        f.extend_from_slice(&64u64.to_le_bytes()); // phoff
        f.extend_from_slice(&0u64.to_le_bytes()); // shoff
        f.extend_from_slice(&0u32.to_le_bytes()); // flags
        for v in [64u16, 56, segments.len() as u16, 64, 0, 0] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        for &(ty, flags, off, vaddr, filesz, memsz) in segments {
            f.extend_from_slice(&ty.to_le_bytes());
            f.extend_from_slice(&flags.to_le_bytes());
            for v in [off, vaddr, vaddr, filesz, memsz, 0x1000] {
                f.extend_from_slice(&v.to_le_bytes());
            }
        }
        f.extend_from_slice(data);
        f
    }

    #[test]
    fn reads_entry_and_load_segments() {
        let data_at = 64 + 3 * 56;
        let file = elf(
            &[
                (PT_LOAD, PF_R | PF_X, data_at, 0x20_1000, 4, 4),
                (6, PF_R, 0, 0, 0, 0), // not PT_LOAD: skipped
                (PT_LOAD, PF_R | PF_W, data_at + 4, 0x20_2000, 2, 0x100),
            ],
            &[1, 2, 3, 4, 5, 6],
        );
        let elf = Elf::parse(&file).unwrap();
        assert_eq!(elf.entry, 0x20_1000);
        let segs: Vec<Segment> = elf.segments().map(Result::unwrap).collect();
        assert_eq!(segs.len(), 2);
        assert_eq!(
            (segs[0].vaddr, segs[0].data, segs[0].flags),
            (0x20_1000, &[1, 2, 3, 4][..], PF_R | PF_X)
        );
        assert_eq!((segs[1].mem_size, segs[1].data), (0x100, &[5, 6][..]));
    }

    #[test]
    fn rejects_bad_files_without_panicking() {
        assert_eq!(Elf::parse(b"not an elf").err(), Some(Error::NotSupported));
        let good = elf(&[(PT_LOAD, PF_R, 120, 0x1000, 4, 4)], &[0; 4]);
        for len in 0..good.len() {
            // Every truncation is an error, at parse time or when reading segments.
            let _ = Elf::parse(&good[..len]).map(|e| e.segments().count());
        }
        let past_end = elf(&[(PT_LOAD, PF_R, 120, 0x1000, 99, 99)], &[0; 4]);
        let seg = Elf::parse(&past_end).unwrap().segments().next().unwrap();
        assert_eq!(seg.err(), Some(Error::Malformed));
        let file_bigger = elf(&[(PT_LOAD, PF_R, 120, 0x1000, 4, 2)], &[0; 4]);
        let seg = Elf::parse(&file_bigger).unwrap().segments().next().unwrap();
        assert_eq!(seg.err(), Some(Error::Malformed));
        let mut many = good.clone();
        many[56..58].copy_from_slice(&999u16.to_le_bytes()); // phnum past the end
        assert_eq!(Elf::parse(&many).err(), Some(Error::Malformed));
    }
}
