//! `imgproc gen <out.png>`: a 1024x1024 test picture (the host makes it once).
//! `imgproc <in.png> <out.png>`: decode, resize to 512x512 (Lanczos3), blur (sigma 1.5),
//! sharpen, brighten, encode; prints the result's size and SHA-256 of its pixels.
use image::{ImageBuffer, Rgb, imageops};
use sha2::{Digest, Sha256};

use seos_workloads::{Rng, arg, hex};

const USAGE: &str = "imgproc gen <out.png> | imgproc <in.png> <out.png>";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if arg(&args, 1, USAGE) == "gen" {
        let mut rng = Rng::new(49);
        let img = ImageBuffer::from_fn(1024, 1024, |x, y| {
            let n = (rng.next() % 32) as u32;
            Rgb([
                ((x * 255 / 1023) + n).min(255) as u8,
                ((y * 255 / 1023) + n).min(255) as u8,
                (((x ^ y) & 255) + n).min(255) as u8,
            ])
        });
        img.save(arg(&args, 2, USAGE)).expect("write");
        return;
    }
    let img = image::open(arg(&args, 1, USAGE)).expect("read").to_rgb8();
    let small = imageops::resize(&img, 512, 512, imageops::FilterType::Lanczos3);
    let blurred = imageops::blur(&small, 1.5);
    let sharp = imageops::unsharpen(&blurred, 1.0, 4);
    let out = imageops::colorops::brighten(&sharp, 12);
    out.save(arg(&args, 2, USAGE)).expect("write");
    println!(
        "imgproc: {}x{} pixels, sha256 {}",
        out.width(),
        out.height(),
        hex(&Sha256::digest(out.as_raw()))
    );
}
