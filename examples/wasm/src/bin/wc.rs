//! `run wc.wasm [file...]`: lines, words and bytes, of each file (in the directories given)
//! or of stdin.
use std::io::Read;

fn count(data: &[u8]) -> (usize, usize, usize) {
    let text = String::from_utf8_lossy(data);
    (
        text.lines().count(),
        text.split_whitespace().count(),
        data.len(),
    )
}

fn main() {
    let files: Vec<String> = std::env::args().skip(1).collect();
    if files.is_empty() {
        let mut data = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut data);
        let (l, w, b) = count(&data);
        println!("{l:>7} {w:>7} {b:>7}");
        return;
    }
    let mut code = 0;
    for f in &files {
        match std::fs::read(f) {
            Ok(data) => {
                let (l, w, b) = count(&data);
                println!("{l:>7} {w:>7} {b:>7} {f}");
            }
            Err(e) => {
                eprintln!("wc: {f}: {e}");
                code = 1;
            }
        }
    }
    std::process::exit(code);
}
