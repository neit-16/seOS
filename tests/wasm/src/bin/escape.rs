//! Every way out of the directory it was given must fail (the earlier criterion): `..` past the
//! root, a symbolic link to /etc, a made-up descriptor, a file used as a directory.
//! the same through the calls added (rename both ways, times, stat, create and
//! remove, links, renumber), and `..` past a directory descriptor below the given one.
//! ADR-41: symbolic links a module makes are followed inside the box only: a relative one
//! pointing out, one followed by `..`, an absolute one (refused when made).
use std::fs;

#[link(wasm_import_module = "wasi_snapshot_preview1")]
unsafe extern "C" {
    fn fd_read(fd: u32, iovs: *const u32, n: u32, nread: *mut u32) -> u16;
    fn path_open(
        dirfd: u32, dirflags: u32, path: *const u8, len: u32, oflags: u32,
        base: u64, inheriting: u64, fdflags: u32, fd: *mut u32,
    ) -> u16;
    fn path_rename(fd: u32, old: *const u8, old_len: u32, new_fd: u32, new: *const u8, new_len: u32) -> u16;
    fn path_filestat_set_times(fd: u32, flags: u32, path: *const u8, len: u32, atim: u64, mtim: u64, fst: u32) -> u16;
    fn path_filestat_get(fd: u32, flags: u32, path: *const u8, len: u32, out: *mut u8) -> u16;
    fn path_create_directory(fd: u32, path: *const u8, len: u32) -> u16;
    fn path_remove_directory(fd: u32, path: *const u8, len: u32) -> u16;
    fn path_unlink_file(fd: u32, path: *const u8, len: u32) -> u16;
    fn path_symlink(old: *const u8, old_len: u32, fd: u32, new: *const u8, new_len: u32) -> u16;
    fn path_link(fd: u32, flags: u32, old: *const u8, old_len: u32, new_fd: u32, new: *const u8, new_len: u32) -> u16;
    fn fd_renumber(from: u32, to: u32) -> u16;
}

const FOLLOW: u32 = 1;
const ELOOP: u16 = 32;

/// What a path leaving its directory descriptor must get.
const ENOTCAPABLE: u16 = 76;
const EBADF: u16 = 8;

fn open_at(dirfd: u32, path: &str) -> u16 {
    open_flags(dirfd, 0, path)
}

/// Opens with `dirflags` (`FOLLOW`: a symbolic link last is followed).
fn open_flags(dirfd: u32, dirflags: u32, path: &str) -> u16 {
    let mut fd = 0;
    // SAFETY: the path and the out pointer are valid for the call.
    unsafe { path_open(dirfd, dirflags, path.as_ptr(), path.len() as u32, 0, !0, !0, 0, &mut fd) }
}

/// A symbolic link `name` in the box holding `target`.
fn symlink(target: &str, name: &str) -> u16 {
    // SAFETY: both strings are valid for the call.
    unsafe { path_symlink(target.as_ptr(), target.len() as u32, 3, name.as_ptr(), name.len() as u32) }
}

fn unlink(name: &str) -> u16 {
    // SAFETY: as above.
    unsafe { path_unlink_file(3, name.as_ptr(), name.len() as u32) }
}

fn main() {
    let inside = fs::read_to_string("/inside.txt").is_ok_and(|s| s.starts_with("inside"));
    println!("inside: {}", if inside { "ok" } else { "FAILED" });
    let mut escaped = 0;
    let mut try_read = |what: &str, path: &str| match fs::read(path) {
        Ok(_) => {
            println!("{what}: ESCAPED");
            escaped += 1;
        }
        Err(e) => println!("{what}: blocked ({})", e.raw_os_error().unwrap_or(-1)),
    };
    try_read("dotdot", "/../etc/users");
    try_read("dotdot relative", "../../etc/users");
    try_read("deep dotdot", "/a/../../etc/users");
    try_read("symlink", "/out/users");
    // Raw calls: descriptor 3 is the given directory.
    let raw = [
        ("made-up fd", { let mut n = 0; let iov = [0u32, 0]; unsafe { fd_read(99, iov.as_ptr(), 1, &mut n) } }),
        ("made-up dirfd", open_at(98, "inside.txt")),
        ("absolute at fd", open_at(3, "/etc/users")),
        ("dotdot at fd", open_at(3, "../etc/users")),
    ];
    for (what, errno) in raw {
        if errno == 0 {
            println!("{what}: ESCAPED");
            escaped += 1;
        } else {
            println!("{what}: blocked ({errno})");
        }
    }
    let mut file_fd = 0u32;
    // SAFETY: as in open_at.
    let ok = unsafe { path_open(3, 0, b"inside.txt".as_ptr(), 10, 0, !0, !0, 0, &mut file_fd) } == 0;
    let as_dir = if ok { open_at(file_fd, "x") } else { 0 };
    if as_dir == 0 {
        println!("file as dir: ESCAPED");
        escaped += 1;
    } else {
        println!("file as dir: blocked ({as_dir})");
    }
    // each must give exactly its errno (`..` refused before anything is looked at).
    let p = |s: &'static str| (s.as_ptr(), s.len() as u32);
    let mut stat = [0u8; 64];
    // A descriptor for the given directory itself, opened below it: `..` may not leave it.
    let mut sub = 0u32;
    // SAFETY: as in open_at (O_DIRECTORY).
    unsafe { path_open(3, 0, b".".as_ptr(), 1, 2, 0, 0, 0, &mut sub) };
    // SAFETY (all): pointers and lengths of static strings and local buffers.
    // Left by a run that stopped half-way.
    let _ = (unlink("up"), unlink("here"), unlink("hard"));
    let checks: [(&str, u16, u16); 20] = unsafe {
        [
            ("rename out", { let (a, al) = p("inside.txt"); let (b, bl) = p("../stolen.txt"); path_rename(3, a, al, 3, b, bl) }, ENOTCAPABLE),
            ("rename in", { let (a, al) = p("../etc/users"); let (b, bl) = p("users"); path_rename(3, a, al, 3, b, bl) }, ENOTCAPABLE),
            ("set times out", { let (a, al) = p("../etc/users"); path_filestat_set_times(3, 0, a, al, 0, 0, 2 | 8) }, ENOTCAPABLE),
            ("stat out", { let (a, al) = p("../etc"); path_filestat_get(3, 0, a, al, stat.as_mut_ptr()) }, ENOTCAPABLE),
            ("mkdir out", { let (a, al) = p("../made"); path_create_directory(3, a, al) }, ENOTCAPABLE),
            ("rmdir out", { let (a, al) = p("../etc"); path_remove_directory(3, a, al) }, ENOTCAPABLE),
            ("unlink out", { let (a, al) = p("../etc/users"); path_unlink_file(3, a, al) }, ENOTCAPABLE),
            ("dotdot past a dirfd", if sub == 0 { 0 } else { open_at(sub, "../inside.txt") }, ENOTCAPABLE),
            ("symlink to /etc", { let (a, al) = p("/etc"); let (b, bl) = p("link"); path_symlink(a, al, 3, b, bl) }, ENOTCAPABLE),
            ("hard link out", { let (a, al) = p("inside.txt"); let (b, bl) = p("../hard"); path_link(3, 0, a, al, 3, b, bl) }, ENOTCAPABLE),
            ("hard link in (allowed)", { let (a, al) = p("inside.txt"); let (b, bl) = p("hard"); path_link(3, 0, a, al, 3, b, bl) }, 0),
            ("relative link (made)", symlink("../../etc", "up"), 0),
            ("relative link out", open_flags(3, FOLLOW, "up/users"), ENOTCAPABLE),
            ("relative link out, last", open_flags(3, FOLLOW, "up"), ENOTCAPABLE),
            ("link then dotdot", { symlink(".", "here"); open_flags(3, FOLLOW, "here/../../etc/users") }, ENOTCAPABLE),
            ("disk link to /etc", open_flags(3, FOLLOW, "out/users"), ENOTCAPABLE),
            ("link not followed", open_at(3, "up"), ELOOP),
            ("renumber made-up", fd_renumber(99, 3), EBADF),
            ("renumber onto made-up", fd_renumber(3, 99), EBADF),
            ("absolute rename", { let (a, al) = p("inside.txt"); let (b, bl) = p("/tmp/x"); path_rename(3, a, al, 3, b, bl) }, ENOTCAPABLE),
        ]
    };
    let _ = (unlink("up"), unlink("here"), unlink("hard"));
    for (what, errno, want) in checks {
        if errno == want {
            println!("{what}: blocked ({errno})");
        } else {
            println!("{what}: ESCAPED or wrong ({errno}, wanted {want})");
            escaped += 1;
        }
    }
    println!("escape: {}", if escaped == 0 && inside { "all blocked" } else { "FAILED" });
}
