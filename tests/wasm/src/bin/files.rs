//! Files in a directory it was given: create, write, read back, seek, list, remove.
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};

fn main() {
    let check = |what: &str, ok: bool| {
        println!("{what}: {}", if ok { "ok" } else { "FAILED" });
        ok
    };
    let mut all = true;
    all &= check("write", fs::write("/note.txt", b"hello files\n").is_ok());
    all &= check("read", fs::read_to_string("/note.txt").is_ok_and(|s| s == "hello files\n"));
    let mut f = fs::OpenOptions::new().read(true).write(true).open("/note.txt").unwrap();
    let mut tail = String::new();
    let seek = f.seek(SeekFrom::Start(6)).is_ok() && f.read_to_string(&mut tail).is_ok();
    all &= check("seek", seek && tail == "files\n");
    let append = fs::OpenOptions::new().append(true).open("/note.txt").and_then(|mut f| f.write_all(b"more\n"));
    all &= check("append", append.is_ok() && fs::metadata("/note.txt").is_ok_and(|m| m.len() == 17));
    all &= check("mkdir", fs::create_dir("/sub").is_ok());
    let names: Vec<String> = fs::read_dir("/")
        .map(|d| d.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    all &= check("list", names.contains(&"note.txt".into()) && names.contains(&"sub".into()));
    all &= check("remove", fs::remove_file("/note.txt").is_ok() && fs::remove_dir("/sub").is_ok());
    // Removed while open: the handle keeps the file (fs frees it at the close).
    let mut k = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open("/keep.txt").unwrap();
    let mut back = String::new();
    let kept = k.write_all(b"a").is_ok()
        && fs::remove_file("/keep.txt").is_ok()
        && fs::metadata("/keep.txt").is_err()
        && k.write_all(b"b").is_ok()
        && k.seek(SeekFrom::Start(0)).is_ok()
        && k.read_to_string(&mut back).is_ok();
    drop(k);
    all &= check("removed while open", kept && back == "ab");
    println!("files: {}", if all { "all ok" } else { "FAILED" });
}
