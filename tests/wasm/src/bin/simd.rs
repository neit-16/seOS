//! a module with SIMD instructions (`simd128`): sums and a dot product in
//! 128-bit lanes, checked against plain code.
use core::arch::wasm32::*;

#[target_feature(enable = "simd128")]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = f32x4_splat(0.0);
    for (x, y) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        let x = f32x4(x[0], x[1], x[2], x[3]);
        let y = f32x4(y[0], y[1], y[2], y[3]);
        acc = f32x4_add(acc, f32x4_mul(x, y));
    }
    f32x4_extract_lane::<0>(acc)
        + f32x4_extract_lane::<1>(acc)
        + f32x4_extract_lane::<2>(acc)
        + f32x4_extract_lane::<3>(acc)
}

#[target_feature(enable = "simd128")]
fn sum_bytes(data: &[u8]) -> u32 {
    let mut acc = u32x4_splat(0);
    for c in data.chunks_exact(16) {
        let v = u8x16(
            c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9], c[10], c[11], c[12], c[13],
            c[14], c[15],
        );
        // Widen 16 bytes to 4 lanes of u32 through u16.
        let lo = u16x8_extend_low_u8x16(v);
        let hi = u16x8_extend_high_u8x16(v);
        acc = u32x4_add(acc, u32x4_extend_low_u16x8(lo));
        acc = u32x4_add(acc, u32x4_extend_high_u16x8(lo));
        acc = u32x4_add(acc, u32x4_extend_low_u16x8(hi));
        acc = u32x4_add(acc, u32x4_extend_high_u16x8(hi));
    }
    u32x4_extract_lane::<0>(acc)
        + u32x4_extract_lane::<1>(acc)
        + u32x4_extract_lane::<2>(acc)
        + u32x4_extract_lane::<3>(acc)
}

fn main() {
    let a: Vec<f32> = (0..1024).map(|i| (i % 7) as f32 * 0.5).collect();
    let b: Vec<f32> = (0..1024).map(|i| (i % 5) as f32 + 1.0).collect();
    let want: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
    let got = dot(&a, &b);
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i * 31 % 251) as u8).collect();
    let want_sum: u32 = bytes.iter().map(|&x| x as u32).sum();
    let got_sum = sum_bytes(&bytes);
    let ok = (got - want).abs() < 0.01 && got_sum == want_sum;
    println!(
        "simd: {} (dot {got} vs {want}, sum {got_sum} vs {want_sum})",
        if ok { "ok" } else { "WRONG" }
    );
    std::process::exit(if ok { 0 } else { 1 });
}
