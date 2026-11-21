//! Random numbers (for password salts and tokens). QEMU can have a virtio-rng
//! (`rng.rs`, mixed in when present); otherwise there is no hardware source we can use: VirtualBox ARM has no RNG device, the Apple M1 has no `RNDR`, and a
//! program at EL0 cannot even read `ID_AA64ISAR0_EL1` to look for it under seL4 (the read
//! traps). So entropy is mixed with SHA-256 into a pool: timing jitter of the counter at start,
//! the RTC, and the seed `fs` keeps on the disk (`ADD_ENTROPY` at every boot; it then stores a
//! fresh one). Output comes from ChaCha20 keyed by the pool, re-keyed after every request (fast
//! key erasure), so an old state cannot be recovered from a later one.

use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};
use sha2::{Digest, Sha256};

/// Counter samples taken at start for jitter.
const SAMPLES: usize = 4096;

pub struct Random {
    pool: [u8; 32],
    rng: ChaCha20Rng,
}

fn ticks() -> u64 {
    let t: u64;
    // SAFETY: the kernel lets EL0 read the virtual counter.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) t) };
    t
}

/// Timing jitter: the counter delta across a short loop with memory accesses varies with
/// interrupts, cache state and the host. Returns the histogram's largest bucket count (low 8
/// bits of the deltas), for the min-entropy estimate -log2(max / SAMPLES) per sample.
fn jitter(h: &mut Sha256) -> usize {
    let mut histogram = [0u16; 256];
    let mut scratch = [0u64; 64];
    let mut prev = ticks();
    for i in 0..SAMPLES {
        for (j, s) in scratch.iter_mut().enumerate() {
            *s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add((i ^ j) as u64);
        }
        core::hint::black_box(&scratch);
        let now = ticks();
        let delta = now.wrapping_sub(prev);
        prev = now;
        histogram[delta as usize & 0xff] += 1;
        h.update(delta.to_le_bytes());
    }
    histogram.iter().copied().max().unwrap_or(0) as usize
}

impl Random {
    /// Seeds from jitter and the RTC. Prints the jitter's min-entropy estimate (the earlier
    /// spike) as METRIC lines: the bucket count and the sample count.
    pub fn new(rtc: u64) -> Random {
        let mut h = Sha256::new();
        h.update(b"seOS random v1");
        h.update(rtc.to_le_bytes());
        let max = jitter(&mut h);
        h.update(ticks().to_le_bytes());
        libos::println!("METRIC entropy_max_bucket={max}");
        libos::println!("METRIC entropy_samples={SAMPLES}");
        let pool: [u8; 32] = h.finalize().into();
        Random {
            pool,
            rng: ChaCha20Rng::from_seed(pool),
        }
    }

    /// Mixes 8 bytes into the pool (the disk's seed, later events).
    pub fn add(&mut self, v: u64) {
        let mut h = Sha256::new();
        h.update(self.pool);
        h.update(v.to_le_bytes());
        h.update(ticks().to_le_bytes());
        self.pool = h.finalize().into();
        self.rng = ChaCha20Rng::from_seed(self.pool);
    }

    /// Mixes bytes from a hardware source into the pool (virtio-rng).
    pub fn add_bytes(&mut self, bytes: &[u8]) {
        let mut h = Sha256::new();
        h.update(self.pool);
        h.update(bytes);
        h.update(ticks().to_le_bytes());
        self.pool = h.finalize().into();
        self.rng = ChaCha20Rng::from_seed(self.pool);
    }

    /// 8 random bytes; then the generator is re-keyed from its own output.
    pub fn next(&mut self) -> u64 {
        let v = self.rng.next_u64();
        let mut key = [0u8; 32];
        self.rng.fill_bytes(&mut key);
        self.rng = ChaCha20Rng::from_seed(key);
        v
    }
}
