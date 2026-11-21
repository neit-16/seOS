//! `run grep.wasm <text> [file...]`: the lines holding `text`, of each file or of stdin.
use std::io::BufRead;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(needle) = args.next() else {
        eprintln!("usage: grep <text> [file...]");
        std::process::exit(2);
    };
    let files: Vec<String> = args.collect();
    let mut found = false;
    let mut scan = |name: Option<&str>, r: &mut dyn BufRead| {
        for line in r.lines().map_while(Result::ok) {
            if line.contains(&needle) {
                found = true;
                match name {
                    Some(n) if files.len() > 1 => println!("{n}:{line}"),
                    _ => println!("{line}"),
                }
            }
        }
    };
    if files.is_empty() {
        scan(None, &mut std::io::stdin().lock());
    }
    for f in &files {
        match std::fs::File::open(f) {
            Ok(file) => scan(Some(f), &mut std::io::BufReader::new(file)),
            Err(e) => eprintln!("grep: {f}: {e}"),
        }
    }
    std::process::exit(if found { 0 } else { 1 });
}
