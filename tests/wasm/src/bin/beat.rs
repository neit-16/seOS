//! A daemon: counts in /count every second in the directory its manifest gives;
//! if /crash appears, removes it and traps, for svcd to start it again.
use std::fs;
use std::time::Duration;

fn main() {
    loop {
        let n: u64 = fs::read_to_string("/count")
            .ok()
            .and_then(|s| s.trim().strip_prefix("beats ")?.parse().ok())
            .unwrap_or(0);
        let _ = fs::write("/count", format!("beats {}\n", n + 1));
        if fs::remove_file("/crash").is_ok() {
            println!("beat: crashing on purpose at {}", n + 1);
            #[cfg(target_arch = "wasm32")]
            core::arch::wasm32::unreachable();
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}
