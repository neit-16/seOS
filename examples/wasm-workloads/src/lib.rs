//! What the workloads share: a deterministic generator (no randomness from the host, so every
//! engine gives the same bytes) and hex.

/// xorshift64*: the same numbers everywhere for a seed.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `args[i]`, or a usage message and exit 2.
pub fn arg(args: &[String], i: usize, usage: &str) -> String {
    match args.get(i) {
        Some(a) => a.clone(),
        None => {
            eprintln!("usage: {usage}");
            std::process::exit(2);
        }
    }
}
