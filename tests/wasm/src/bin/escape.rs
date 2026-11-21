//! Every way out of the directory it was given must fail (the earlier criterion): `..` past the
//! root, a symbolic link to /etc, a made-up descriptor, a file used as a directory.
use std::fs;

#[link(wasm_import_module = "wasi_snapshot_preview1")]
unsafe extern "C" {
    fn fd_read(fd: u32, iovs: *const u32, n: u32, nread: *mut u32) -> u16;
    fn path_open(
        dirfd: u32, dirflags: u32, path: *const u8, len: u32, oflags: u32,
        base: u64, inheriting: u64, fdflags: u32, fd: *mut u32,
    ) -> u16;
}

fn open_at(dirfd: u32, path: &str) -> u16 {
    let mut fd = 0;
    // SAFETY: the path and the out pointer are valid for the call.
    unsafe { path_open(dirfd, 0, path.as_ptr(), path.len() as u32, 0, !0, !0, 0, &mut fd) }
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
    println!("escape: {}", if escaped == 0 && inside { "all blocked" } else { "FAILED" });
}
