//! Host tests against images made by `mke2fs` and checked by `e2fsck` and `debugfs`
//! (e2fsprogs; keg-only on Homebrew, so looked up in /opt/homebrew/opt/e2fsprogs/sbin).

use super::*;

const ME: Owner = Owner {
    uid: 1000,
    gid: 100,
    perm: 0o644,
};
const DIR: Owner = Owner {
    uid: 1000,
    gid: 100,
    perm: 0o755,
};
use std::process::Command;

struct Image(Vec<u8>);

impl Blocks for Image {
    fn get(&mut self, n: u64) -> Result<&mut [u8], Error> {
        let at = n as usize * BLOCK;
        self.0.get_mut(at..at + BLOCK).ok_or(Error::Io)
    }
    fn dirty(&mut self, _n: u64) {}
}

fn tool(name: &str) -> Command {
    let keg = format!("/opt/homebrew/opt/e2fsprogs/sbin/{name}");
    Command::new(if std::path::Path::new(&keg).exists() {
        keg
    } else {
        name.into()
    })
}

fn e2fsprogs_available() -> bool {
    tool("mke2fs").arg("-V").output().is_ok()
}

fn fresh_image(dir: &std::path::Path, mib: u32) -> Vec<u8> {
    let img = dir.join("fs.img");
    let out = tool("mke2fs")
        .args(["-q", "-t", "ext2", "-b", "4096", "-O", "^dir_index", "-F"])
        .arg(&img)
        .arg(format!("{mib}M"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(img).unwrap()
}

fn fsck(dir: &std::path::Path, image: &[u8]) {
    let img = dir.join("check.img");
    std::fs::write(&img, image).unwrap();
    let out = tool("e2fsck").arg("-fn").arg(&img).output().unwrap();
    assert!(
        out.status.success(),
        "e2fsck:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn debugfs_cat(dir: &std::path::Path, image: &[u8], path: &str) -> Vec<u8> {
    let img = dir.join("cat.img");
    std::fs::write(&img, image).unwrap();
    let out = tool("debugfs")
        .args(["-R", &format!("cat {path}")])
        .arg(&img)
        .output()
        .unwrap();
    out.stdout
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn files_dirs_and_fsck() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let mut fs = Ext2::mount(Image(fresh_image(&tmp, 32))).unwrap();
    let now = 1_700_000_000;
    let docs = fs.mkdir(ROOT, "docs", DIR, now).unwrap();
    let note = fs.create(docs, "note.txt", ME, now).unwrap();
    assert_eq!(fs.write(note, 0, b"xin chao\n", now).unwrap(), 9);
    // A file past the direct and single-indirect blocks (12 + 1024 blocks = 4 MiB + 48 KiB).
    let big = fs.create(ROOT, "big.bin", ME, now).unwrap();
    let data = pattern(5 << 20, 3);
    for chunk in data.chunks(60_000).enumerate() {
        fs.write(big, chunk.0 as u64 * 60_000, chunk.1, now)
            .unwrap();
    }
    let mut back = vec![0u8; data.len()];
    assert_eq!(fs.read(big, 0, &mut back).unwrap(), data.len());
    assert!(back == data);
    assert_eq!(fs.stat(big).unwrap().size, data.len() as u64);
    // Many entries: directory blocks get appended.
    for i in 0..300 {
        fs.create(docs, &format!("file-{i:03}.txt"), ME, now)
            .unwrap();
    }
    assert!(fs.lookup(docs, "file-299.txt").is_ok());
    for i in (0..300).step_by(2) {
        fs.unlink(docs, &format!("file-{i:03}.txt"), now).unwrap();
    }
    assert_eq!(fs.lookup(docs, "file-100.txt"), Err(Error::NotFound));
    let mut names = Vec::new();
    let mut pos = 0;
    while let Some((e, next)) = fs.readdir(docs, pos).unwrap() {
        names.push(e.name);
        pos = next;
    }
    assert_eq!(names.iter().filter(|n| n.starts_with("file-")).count(), 150);
    // Rename across directories, remove, truncate.
    let old = fs.mkdir(ROOT, "old", DIR, now).unwrap();
    fs.rename(docs, "note.txt", old, "moved.txt", now).unwrap();
    assert_eq!(fs.resolve("/old/moved.txt").unwrap(), note);
    fs.rename(ROOT, "old", docs, "inner", now).unwrap();
    assert_eq!(fs.resolve("/docs/inner/moved.txt").unwrap(), note);
    let inner = fs.resolve("/docs/inner").unwrap();
    assert_eq!(
        fs.rename(ROOT, "docs", inner, "loop", now),
        Err(Error::Invalid)
    );
    assert_eq!(fs.rmdir(docs, "inner", now), Err(Error::NotEmpty));
    let inner = fs.resolve("/docs/inner").unwrap();
    fs.unlink(inner, "moved.txt", now).unwrap();
    fs.rmdir(docs, "inner", now).unwrap();
    fs.truncate(big, 0, now).unwrap();
    assert_eq!(fs.stat(big).unwrap().size, 0);
    fs.write(big, 0, b"small", now).unwrap();
    let (total, free) = fs.statfs();
    assert!(free < total);
    fs.sync().unwrap();
    // Owners and permissions are stored, and chmod/chown change them.
    let st = fs.stat(big).unwrap();
    assert_eq!((st.uid, st.gid, st.perm), (1000, 100, 0o644));
    fs.set_attr(big, Some(0o600), Some((0, 0))).unwrap();
    let st = fs.stat(big).unwrap();
    assert_eq!(
        (st.uid, st.gid, st.perm, st.kind),
        (0, 0, 0o600, Kind::File)
    );
    let image = fs.blocks_mut().0.clone();
    fsck(&tmp, &image);
    assert_eq!(debugfs_cat(&tmp, &image, "/big.bin"), b"small");
    // A note written by us is readable by the host tools, and the reverse.
    let n2 = fs.create(docs, "hello.txt", ME, now).unwrap();
    fs.write(n2, 0, b"from seOS\n", now).unwrap();
    fs.sync().unwrap();
    let image = fs.blocks_mut().0.clone();
    assert_eq!(debugfs_cat(&tmp, &image, "/docs/hello.txt"), b"from seOS\n");
    fsck(&tmp, &image);
}

/// a file removed while still open keeps its blocks for the handle that writes on,
/// and gives them back when released. Before, `fs` freed them at once and the later write
/// took a block for a free inode (e2fsck: "Block bitmap differences").
#[test]
fn removed_while_open_then_released() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let mut fs = Ext2::mount(Image(fresh_image(&tmp, 8))).unwrap();
    let now = 1_700_000_000;
    let free_before = fs.statfs().1;
    let f = fs.create(ROOT, "crash", ME, now).unwrap();
    let ino = fs.unlink_keep(ROOT, "crash", now).unwrap();
    assert_eq!(ino, f);
    assert_eq!(fs.lookup(ROOT, "crash"), Err(Error::NotFound));
    // The handle still open writes on: the inode is still the file's.
    assert_eq!(fs.write(f, 0, b"x\n", now).unwrap(), 2);
    assert!(fs.statfs().1 < free_before);
    fs.release(f, now).unwrap();
    assert_eq!(fs.statfs().1, free_before);
    // A file still linked elsewhere is not freed.
    let g = fs.create(ROOT, "kept", ME, now).unwrap();
    fs.release(g, now).unwrap();
    assert_eq!(fs.lookup(ROOT, "kept"), Ok(g));
    fs.sync().unwrap();
    let image = fs.blocks_mut().0.clone();
    fsck(&tmp, &image);
}

#[test]
fn reads_what_mke2fs_populated() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let tree = tmp.join("tree");
    std::fs::create_dir_all(tree.join("bin")).unwrap();
    std::fs::write(tree.join("bin/prog"), pattern(70_000, 9)).unwrap();
    std::fs::write(tree.join("readme"), b"hi").unwrap();
    // ADR-41: links as Linux makes them, a fast one (in the inode) and one in a block.
    let long = "x/".repeat(40) + "end";
    std::os::unix::fs::symlink("/etc", tree.join("out")).unwrap();
    std::os::unix::fs::symlink(&long, tree.join("long")).unwrap();
    let img = tmp.join("pop.img");
    let out = tool("mke2fs")
        .args([
            "-q",
            "-t",
            "ext2",
            "-b",
            "4096",
            "-O",
            "^dir_index",
            "-F",
            "-d",
        ])
        .arg(&tree)
        .arg(&img)
        .arg("8M")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut fs = Ext2::mount(Image(std::fs::read(img).unwrap())).unwrap();
    let prog = fs.resolve("/bin/prog").unwrap();
    let mut buf = vec![0u8; 70_000];
    assert_eq!(fs.read(prog, 0, &mut buf).unwrap(), 70_000);
    assert!(buf == pattern(70_000, 9));
    let readme = fs.resolve("/readme").unwrap();
    assert_eq!(fs.stat(readme).unwrap().kind, Kind::File);
    assert_eq!(fs.resolve("/bin/missing"), Err(Error::NotFound));
    let out = fs.resolve("/out").unwrap();
    assert_eq!(fs.stat(out).unwrap().kind, Kind::Symlink);
    assert_eq!(fs.readlink(out).unwrap(), "/etc");
    let l = fs.resolve("/long").unwrap();
    assert_eq!(fs.readlink(l).unwrap(), long);
    // Never read as data: the inode's target bytes are no block numbers.
    assert_eq!(fs.read(out, 0, &mut buf), Err(Error::Invalid));
    assert_eq!(fs.readlink(readme), Err(Error::Invalid));
}

/// ADR-41: symbolic links (fast and in a block) and hard links, made, read, removed; the
/// image stays clean for e2fsck and every block and inode comes back.
#[test]
fn symlinks_and_hard_links() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let mut fs = Ext2::mount(Image(fresh_image(&tmp, 8))).unwrap();
    let now = 1_700_000_000;
    let free = fs.statfs().1;
    let link = Owner { perm: 0o777, ..ME };
    let short = fs.symlink(ROOT, "short", "target", link, now).unwrap();
    let long = "d/".repeat(100);
    let slow = fs.symlink(ROOT, "slow", &long, link, now).unwrap();
    assert_eq!(fs.readlink(short).unwrap(), "target");
    assert_eq!(fs.readlink(slow).unwrap(), long);
    assert_eq!(fs.stat(short).unwrap().kind, Kind::Symlink);
    assert_eq!(fs.stat(short).unwrap().size, 6);
    assert_eq!(
        fs.symlink(ROOT, "short", "x", link, now),
        Err(Error::Exists)
    );
    assert_eq!(
        fs.symlink(ROOT, "e", "", link, now),
        Err(Error::NameTooLong)
    );
    let huge = "a".repeat(SYMLINK_MAX + 1);
    assert_eq!(
        fs.symlink(ROOT, "h", &huge, link, now),
        Err(Error::NameTooLong)
    );
    let kinds: Vec<_> = {
        let mut v = Vec::new();
        let mut pos = 0;
        while let Some((e, next)) = fs.readdir(ROOT, pos).unwrap() {
            v.push((e.name, e.kind));
            pos = next;
        }
        v
    };
    assert!(kinds.contains(&("short".into(), Kind::Symlink)));
    let mut buf = [0u8; 8];
    assert_eq!(fs.read(short, 0, &mut buf), Err(Error::Invalid));
    assert_eq!(fs.write(slow, 0, b"x", now), Err(Error::Invalid));
    assert_eq!(fs.truncate(short, 0, now), Err(Error::Invalid));
    // Times change on the link itself.
    fs.set_times(short, None, Some((now - 200, 5))).unwrap();
    assert_eq!(fs.stat(short).unwrap().mtime, now - 200);
    assert_eq!(fs.readlink(short).unwrap(), "target");
    // Hard links: one inode, two names, two links; freed with its last name.
    let sub = fs.mkdir(ROOT, "sub", DIR, now).unwrap();
    let file = fs.create(ROOT, "file", ME, now).unwrap();
    fs.write(file, 0, &pattern(10_000, 1), now).unwrap();
    fs.link(sub, "again", file, now).unwrap();
    assert_eq!(fs.resolve("/sub/again").unwrap(), file);
    assert_eq!(fs.stat(file).unwrap().links, 2);
    assert_eq!(fs.link(sub, "again", file, now), Err(Error::Exists));
    assert_eq!(fs.link(ROOT, "file", file, now), Err(Error::Exists));
    assert_eq!(fs.link(ROOT, "d", sub, now), Err(Error::IsDir));
    fs.link(ROOT, "short2", short, now).unwrap();
    let short2 = fs.resolve("/short2").unwrap();
    assert_eq!(short2, short);
    assert_eq!(fs.readlink(short2).unwrap(), "target");
    fs.sync().unwrap();
    fsck(&tmp, &fs.blocks_mut().0.clone());
    fs.unlink(ROOT, "file", now).unwrap();
    let mut back = vec![0u8; 10_000];
    assert_eq!(fs.read(file, 0, &mut back).unwrap(), 10_000);
    assert!(back == pattern(10_000, 1));
    assert_eq!(fs.stat(file).unwrap().links, 1);
    fs.unlink(sub, "again", now).unwrap();
    fs.rmdir(ROOT, "sub", now).unwrap();
    for name in ["short", "short2", "slow"] {
        fs.unlink(ROOT, name, now).unwrap();
    }
    fs.sync().unwrap();
    assert_eq!(fs.statfs().1, free, "every block given back");
    fsck(&tmp, &fs.blocks_mut().0.clone());
}

/// Removed on drop: each run used to leave ~35 MiB of images in the temp dir.
struct TempDir(std::path::PathBuf);

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> TempDir {
    // One per call: the tests run in parallel and each removes its directory first.
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("ext2-test-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// a file cut to any size keeps what
/// lies before it and gives back the blocks after it, direct, single and double indirect;
/// grown again, the gap reads as zeros. Times keep their nanoseconds. e2fsck finds nothing.
#[test]
fn truncate_to_any_size_and_times() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let mut fs = Ext2::mount(Image(fresh_image(&tmp, 32))).unwrap();
    let now = 1_700_000_000;
    let (_, free_at_start) = fs.statfs();
    let f = fs.create(ROOT, "cut.bin", ME, now).unwrap();
    let data = pattern(6 << 20, 7);
    fs.write(f, 0, &data, now).unwrap();
    let (_, free_full) = fs.statfs();
    // Into the double-indirect range, then single, then direct, then nothing.
    for size in [(5 << 20) + 123u64, (2 << 20) + 5, 40_000, 4096, 0] {
        fs.truncate(f, size, now + 1).unwrap();
        let st = fs.stat(f).unwrap();
        assert_eq!(st.size, size);
        let mut back = vec![0u8; data.len()];
        assert_eq!(fs.read(f, 0, &mut back).unwrap(), size as usize);
        assert!(
            back[..size as usize] == data[..size as usize],
            "size {size}"
        );
        fs.sync().unwrap();
        let image = fs.blocks_mut().0.clone();
        fsck(&tmp, &image);
    }
    // Every block came back: only the inode itself is left.
    let (_, free_empty) = fs.statfs();
    assert!(free_full < free_empty);
    assert_eq!(free_empty, free_at_start);
    // Cut mid-block, then grown: the bytes after the cut are zeros, not the old data.
    fs.write(f, 0, &data[..10_000], now).unwrap();
    fs.truncate(f, 5000, now).unwrap();
    fs.truncate(f, 3 << 20, now).unwrap();
    let mut back = vec![0xffu8; 3 << 20];
    assert_eq!(fs.read(f, 0, &mut back).unwrap(), 3 << 20);
    assert!(back[..5000] == data[..5000]);
    assert!(back[5000..].iter().all(|&b| b == 0));
    // A hole costs no blocks.
    let (_, free_hole) = fs.statfs();
    assert_eq!(free_at_start - free_hole, 2);
    // Times: nanoseconds kept, each set alone; a write sets whole seconds again.
    fs.set_times(f, None, Some((now - 5, 999_999_900))).unwrap();
    let st = fs.stat(f).unwrap();
    assert_eq!((st.mtime, st.mtime_ns), (now - 5, 999_999_900));
    let atime = (st.atime, st.atime_ns);
    fs.set_times(f, Some((now - 9, 42)), None).unwrap();
    let st = fs.stat(f).unwrap();
    assert_eq!((st.atime, st.atime_ns), (now - 9, 42));
    assert_ne!((st.atime, st.atime_ns), atime);
    assert_eq!((st.mtime, st.mtime_ns), (now - 5, 999_999_900));
    fs.write(f, 0, b"x", now + 7).unwrap();
    let st = fs.stat(f).unwrap();
    assert_eq!((st.mtime, st.mtime_ns), (now + 7, 0));
    fs.sync().unwrap();
    let image = fs.blocks_mut().0.clone();
    fsck(&tmp, &image);
    // What mke2fs made has its extra fields: times set on the root directory survive a
    // fresh mount.
    fs.set_times(ROOT, Some((now, 1)), Some((now, 2))).unwrap();
    fs.sync().unwrap();
    let image = fs.blocks_mut().0.clone();
    let mut again = Ext2::mount(Image(image.clone())).unwrap();
    let st = again.stat(ROOT).unwrap();
    assert_eq!((st.atime_ns, st.mtime_ns), (1, 2));
    fsck(&tmp, &image);
}

/// rename as POSIX says: a file replaces a file, a directory an empty directory;
/// not a non-empty one, not a file over a directory or the reverse.
#[test]
fn rename_over_existing() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let mut fs = Ext2::mount(Image(fresh_image(&tmp, 8))).unwrap();
    let now = 1_700_000_000;
    let a = fs.create(ROOT, "a", ME, now).unwrap();
    fs.write(a, 0, b"a", now).unwrap();
    let b = fs.create(ROOT, "b", ME, now).unwrap();
    fs.write(b, 0, b"b", now).unwrap();
    fs.rename(ROOT, "a", ROOT, "b", now).unwrap();
    assert_eq!(fs.lookup(ROOT, "a"), Err(Error::NotFound));
    assert_eq!(fs.lookup(ROOT, "b").unwrap(), a);
    let src = fs.mkdir(ROOT, "src", DIR, now).unwrap();
    fs.mkdir(ROOT, "empty", DIR, now).unwrap();
    fs.rename(ROOT, "src", ROOT, "empty", now).unwrap();
    assert_eq!(fs.lookup(ROOT, "empty").unwrap(), src);
    let full = fs.mkdir(ROOT, "full", DIR, now).unwrap();
    fs.create(full, "x", ME, now).unwrap();
    assert_eq!(
        fs.rename(ROOT, "empty", ROOT, "full", now),
        Err(Error::NotEmpty)
    );
    assert_eq!(fs.rename(ROOT, "empty", ROOT, "b", now), Err(Error::NotDir));
    assert_eq!(fs.rename(ROOT, "b", ROOT, "full", now), Err(Error::IsDir));
    fs.sync().unwrap();
    let image = fs.blocks_mut().0.clone();
    fsck(&tmp, &image);
}

/// block searches start after the last block taken. Filling the disk, freeing a
/// file in the middle and writing again must find those blocks (the search wraps), and leave
/// bitmaps `e2fsck` agrees with.
#[test]
fn allocator_wraps_and_reuses() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let mut fs = Ext2::mount(Image(fresh_image(&tmp, 8))).unwrap();
    let now = 1_700_000_000;
    let chunk = pattern(256 << 10, 7);
    let mut files = Vec::new();
    'fill: for i in 0.. {
        let f = fs.create(ROOT, &format!("f{i}"), ME, now).unwrap();
        files.push(f);
        if fs.write(f, 0, &chunk, now).is_err() {
            break 'fill;
        }
    }
    assert!(files.len() > 10, "{} files", files.len());
    let middle = files.len() / 2;
    fs.unlink(ROOT, &format!("f{middle}"), now).unwrap();
    let again = fs.create(ROOT, "again", ME, now).unwrap();
    assert_eq!(fs.write(again, 0, &chunk, now).unwrap(), chunk.len());
    let mut back = vec![0u8; chunk.len()];
    assert_eq!(fs.read(again, 0, &mut back).unwrap(), chunk.len());
    assert!(back == chunk);
    fs.sync().unwrap();
    let image = fs.blocks_mut().0.clone();
    fsck(&tmp, &image);
}

// ---- ADR-52: the journal, crash at every phase of a flush ----

fn fresh_ext3(dir: &std::path::Path, mib: u32) -> Vec<u8> {
    let img = dir.join("fs3.img");
    let out = tool("mke2fs")
        .args([
            "-q",
            "-t",
            "ext3",
            "-b",
            "4096",
            "-O",
            "^dir_index",
            "-J",
            "size=4",
            "-F",
        ])
        .arg(&img)
        .arg(format!("{mib}M"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(img).unwrap()
}

/// A write-back cache over a disk image, as `fs`'s: dirty blocks kept with their kind (the
/// last marking wins).
struct Mem {
    disk: Vec<u8>,
    cache: std::collections::BTreeMap<u64, Vec<u8>>,
    dirty: std::collections::BTreeMap<u64, bool>,
    journal: Option<journal::Journal>,
}

impl Mem {
    fn new(disk: Vec<u8>) -> Mem {
        Mem {
            disk,
            cache: Default::default(),
            dirty: Default::default(),
            journal: None,
        }
    }
}

impl Blocks for Mem {
    fn get(&mut self, n: u64) -> Result<&mut [u8], Error> {
        let at = n as usize * BLOCK;
        if at + BLOCK > self.disk.len() {
            return Err(Error::Io);
        }
        let disk = &self.disk;
        Ok(self
            .cache
            .entry(n)
            .or_insert_with(|| disk[at..at + BLOCK].to_vec()))
    }
    fn dirty(&mut self, n: u64) {
        self.dirty.insert(n, true);
    }
    fn dirty_data(&mut self, n: u64) {
        self.dirty.insert(n, false);
    }
    fn journal(&mut self, journal: journal::Journal) {
        self.journal = Some(journal);
    }
}

/// The disk writes of one flush, in phases (a disk may finish a phase's in any order; the
/// next phase starts once they are all done): data; descriptors, copies and the live journal
/// superblock; the commit; the metadata home; the empty journal superblock.
fn flush_phases(fs: &mut Ext2<Mem>) -> Vec<Vec<(u64, Vec<u8>)>> {
    fs.sync().unwrap();
    let m = fs.blocks_mut();
    let data: Vec<(u64, Vec<u8>)> = m
        .dirty
        .iter()
        .filter(|(_, meta)| !**meta)
        .map(|(n, _)| (*n, m.cache[n].clone()))
        .collect();
    let meta: Vec<(u64, Vec<u8>)> = m
        .dirty
        .iter()
        .filter(|(_, meta)| **meta)
        .map(|(n, _)| (*n, m.cache[n].clone()))
        .collect();
    m.dirty.clear();
    let homes: Vec<u64> = meta.iter().map(|b| b.0).collect();
    let words: Vec<u32> = meta
        .iter()
        .map(|b| u32::from_be_bytes(b.1[..4].try_into().unwrap()))
        .collect();
    let j = fs.blocks_mut().journal.as_mut().unwrap();
    if homes.is_empty() {
        return vec![data];
    }
    assert!(j.fits(homes.len()));
    let plan = j.plan(&homes, &mut |i| words[i]);
    let mut log: Vec<(u64, Vec<u8>)> = plan.descriptors.clone();
    for (k, &at) in plan.copies.iter().enumerate() {
        let mut copy = meta[k].1.clone();
        if plan.escape[k] {
            copy[..4].fill(0);
        }
        log.push((at, copy));
    }
    log.push(plan.live.clone());
    vec![data, log, vec![plan.commit], meta, vec![plan.empty]]
}

fn apply(disk: &mut [u8], writes: &[(u64, Vec<u8>)]) {
    for (n, b) in writes {
        let at = *n as usize * BLOCK;
        disk[at..at + BLOCK].copy_from_slice(b);
    }
}

/// Some of a phase's writes, by `seed` (0: none, 1: all, else a pseudo-random subset).
fn some(writes: &[(u64, Vec<u8>)], seed: u64) -> Vec<(u64, Vec<u8>)> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    writes
        .iter()
        .filter(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            seed == 1 || (seed > 1 && x & 1 == 1)
        })
        .cloned()
        .collect()
}

/// The host's own replay: `e2fsck -E journal_only` replays the journal and repairs nothing
/// else (the strict `fsck` after it then sees what the replay left).
fn host_replay(dir: &std::path::Path, image: &[u8]) -> Vec<u8> {
    let img = dir.join("fix.img");
    std::fs::write(&img, image).unwrap();
    let out = tool("e2fsck")
        .args(["-y", "-E", "journal_only"])
        .arg(&img)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "e2fsck -E journal_only:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    std::fs::read(img).unwrap()
}

#[test]
fn journal_survives_a_crash_at_every_phase() {
    if !e2fsprogs_available() {
        eprintln!("skipped: e2fsprogs not installed");
        return;
    }
    let tmp = tempdir();
    let now = 1_700_000_000;
    let mut fs = Ext2::mount(Mem::new(fresh_ext3(&tmp, 32))).unwrap();
    // Flush 1, whole: what was "fsync"ed.
    let docs = fs.mkdir(ROOT, "docs", DIR, now).unwrap();
    let kept = fs.create(docs, "kept.txt", ME, now).unwrap();
    let kept_data = pattern(100_000, 7);
    fs.write(kept, 0, &kept_data, now).unwrap();
    // A directory the next flush removes: its blocks freed there must not be reused for file
    // data written before that flush commits (the power cut test found it).
    let gone = fs.mkdir(ROOT, "gone", DIR, now).unwrap();
    for i in 0..40 {
        fs.create(gone, &format!("entry-with-a-long-name-{i:03}"), ME, now)
            .unwrap();
    }
    let phases = flush_phases(&mut fs);
    assert_eq!(phases.len(), 5, "metadata changed: a transaction");
    let mut disk = fs.blocks_mut().disk.clone();
    for p in &phases {
        apply(&mut disk, p);
    }
    fsck(&tmp, &disk);
    // Flush 2 crashes. Its operations touch many metadata blocks: new files, a directory
    // growing, a removal, a truncation, a rename.
    let mut fs = Ext2::mount(Mem::new(disk.clone())).unwrap();
    let docs = fs.resolve("/docs").unwrap();
    let gone = fs.resolve("/gone").unwrap();
    for i in 0..40 {
        fs.unlink(gone, &format!("entry-with-a-long-name-{i:03}"), now)
            .unwrap();
    }
    fs.rmdir(ROOT, "gone", now).unwrap();
    for i in 0..120 {
        let f = fs.create(docs, &format!("n{i:03}"), ME, now).unwrap();
        fs.write(f, 0, &pattern(5000, i as u8), now).unwrap();
    }
    let big = fs.create(ROOT, "big.bin", ME, now).unwrap();
    fs.write(big, 0, &pattern(300_000, 9), now).unwrap();
    fs.truncate(big, 70_000, now).unwrap();
    fs.unlink(docs, "n005", now).unwrap();
    fs.rename(docs, "n006", ROOT, "moved", now).unwrap();
    let base = fs.blocks_mut().disk.clone();
    let phases = flush_phases(&mut fs);
    let mut tried = 0;
    for crash in 0..phases.len() {
        for seed in [0, 1, 2, 3, 5] {
            let mut d = base.clone();
            for p in &phases[..crash] {
                apply(&mut d, p);
            }
            apply(&mut d, &some(&phases[crash], seed));
            // seOS: mount (replays), then a flush writes the replayed homes.
            let mut again = Ext2::mount(Mem::new(d.clone())).unwrap();
            let f = again.resolve("/docs/kept.txt").unwrap();
            let mut back = vec![0u8; kept_data.len()];
            assert_eq!(again.read(f, 0, &mut back).unwrap(), kept_data.len());
            assert!(
                back == kept_data,
                "crash {crash}/{seed}: an fsync'd file changed"
            );
            let mut after = again.blocks_mut().disk.clone();
            for p in flush_phases(&mut again) {
                apply(&mut after, &p);
            }
            fsck(&tmp, &after);
            // The host: e2fsck replays the journal itself.
            let replayed = host_replay(&tmp, &d);
            fsck(&tmp, &replayed);
            tried += 1;
        }
    }
    assert!(tried >= 20);
}

#[test]
fn journal_escapes_its_magic() {
    let map: Vec<u64> = (100..164).collect();
    let mut sb = vec![0u8; BLOCK];
    sb[..4].copy_from_slice(&journal::MAGIC.to_be_bytes());
    sb[4..8].copy_from_slice(&4u32.to_be_bytes());
    sb[12..16].copy_from_slice(&(BLOCK as u32).to_be_bytes());
    sb[16..20].copy_from_slice(&64u32.to_be_bytes());
    sb[20..24].copy_from_slice(&1u32.to_be_bytes());
    sb[24..28].copy_from_slice(&7u32.to_be_bytes());
    let mut j = journal::Journal::open(map, &sb).unwrap();
    let homes = [10u64, 11, 12];
    let mut contents: Vec<Vec<u8>> = (0..3).map(|i| vec![i as u8 + 1; BLOCK]).collect();
    contents[1][..4].copy_from_slice(&journal::MAGIC.to_be_bytes());
    let words: Vec<u32> = contents
        .iter()
        .map(|c| u32::from_be_bytes(c[..4].try_into().unwrap()))
        .collect();
    let plan = j.plan(&homes, &mut |i| words[i]);
    assert_eq!(plan.escape, vec![false, true, false]);
    // The disk after the commit, before the homes: replay gives the contents back, unescaped.
    let mut disk: std::collections::BTreeMap<u64, Vec<u8>> = Default::default();
    for (at, b) in &plan.descriptors {
        disk.insert(*at, b.clone());
    }
    for (k, at) in plan.copies.iter().enumerate() {
        let mut c = contents[k].clone();
        if plan.escape[k] {
            c[..4].fill(0);
        }
        disk.insert(*at, c);
    }
    disk.insert(plan.commit.0, plan.commit.1.clone());
    let live = journal::Journal::open((100..164).collect(), &plan.live.1).unwrap();
    let (pending, next) = live
        .pending(&mut |n| Ok(disk.get(&n).cloned().unwrap_or(vec![0; BLOCK])))
        .unwrap();
    assert_eq!(next, 8);
    assert_eq!(pending.len(), 3);
    for (k, (home, data)) in pending.iter().enumerate() {
        assert_eq!(*home, homes[k]);
        assert!(*data == contents[k]);
    }
    // Without the commit: nothing.
    disk.remove(&plan.commit.0);
    let (pending, _) = live
        .pending(&mut |n| Ok(disk.get(&n).cloned().unwrap_or(vec![0; BLOCK])))
        .unwrap();
    assert!(pending.is_empty());
}
