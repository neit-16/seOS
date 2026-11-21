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
    assert_eq!(fs.lookup(docs, "file-299.txt").is_ok(), true);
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
    fs.truncate(big, now).unwrap();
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
