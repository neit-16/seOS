#![feature(wasi_ext)]
#![cfg_attr(target_env = "p2", feature(wasip2))]
//! ADR-43: the earlier escape test for a WASI Preview 2 component (built for
//! wasm32-wasip2, so std's files go through `wasi:filesystem`). Every way out of the directory it
//! was given must fail; what is inside must work. Run with `--dir <box>:/` (the box holds
//! inside.txt and `out`, a symbolic link to /etc).
use std::fs;

fn main() {
    let inside = fs::read_to_string("/inside.txt").is_ok_and(|s| s.starts_with("inside"));
    println!("inside: {}", if inside { "ok" } else { "FAILED" });
    let _ = (fs::remove_file("/up"), fs::remove_file("/hard"));
    let tries: [(&str, bool); 16] = [
        ("dotdot", fs::read("/../etc/users").is_ok()),
        ("dotdot relative", fs::read("../../etc/users").is_ok()),
        ("deep dotdot", fs::read("/a/../../etc/users").is_ok()),
        ("disk link to /etc", fs::read("/out/users").is_ok()),
        ("stat out", fs::metadata("/../etc").is_ok()),
        ("list out", fs::read_dir("/../etc").is_ok()),
        ("rename out", fs::rename("/inside.txt", "/../stolen.txt").is_ok()),
        ("rename in", fs::rename("/../etc/users", "/users").is_ok()),
        ("mkdir out", fs::create_dir("/../made").is_ok()),
        ("rmdir out", fs::remove_dir("/../etc").is_ok()),
        ("unlink out", fs::remove_file("/../etc/users").is_ok()),
        ("hard link out", fs::hard_link("/inside.txt", "/../hard").is_ok()),
        ("write out", fs::write("/../etc/x", b"x").is_ok()),
        ("symlink to /etc", std::os::wasi::fs::symlink_path("/etc", "/link").is_ok()),
        ("relative link out", std::os::wasi::fs::symlink_path("../../etc", "/up").is_ok() && fs::read("/up/users").is_ok()),
        ("remove the box", fs::remove_dir("/").is_ok()),
    ];
    let mut escaped = 0;
    for (what, ok) in tries {
        if ok { println!("{what}: ESCAPED"); escaped += 1 } else { println!("{what}: blocked") }
    }
    let hard = fs::hard_link("/inside.txt", "/hard").is_ok() && fs::read_to_string("/hard").is_ok_and(|s| s.starts_with("inside"));
    println!("hard link in: {}", if hard { "ok" } else { "FAILED" });
    let _ = (fs::remove_file("/up"), fs::remove_file("/hard"));
    println!("escape2: {}", if escaped == 0 && inside && hard { "all blocked" } else { "FAILED" });
}
