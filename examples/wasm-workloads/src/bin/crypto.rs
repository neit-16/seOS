//! `crypto <file>`: RustCrypto's hashes, AEADs and signatures over a file, keys from a fixed
//! seed; prints each digest, tag and signature.
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use blake2::Blake2b512;
use chacha20poly1305::ChaCha20Poly1305;
use ed25519_dalek::{Signer, SigningKey, Verifier};
use sha2::{Digest, Sha256, Sha512};
use sha3::Sha3_256;

use seos_workloads::{Rng, arg, hex};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let data = std::fs::read(arg(&args, 1, "crypto <file>")).expect("read");
    let mut rng = Rng::new(1);
    let mut key = [0u8; 32];
    for b in key.iter_mut() {
        *b = rng.next() as u8;
    }
    println!("crypto: {} bytes", data.len());
    println!("sha256 {}", hex(&Sha256::digest(&data)));
    println!("sha512 {}", hex(&Sha512::digest(&data)));
    println!("sha3-256 {}", hex(&Sha3_256::digest(&data)));
    println!("blake2b {}", hex(&Blake2b512::digest(&data)));
    let nonce = [7u8; 12];
    let aes = Aes256Gcm::new_from_slice(&key).unwrap();
    let sealed = aes.encrypt(Nonce::from_slice(&nonce), &data[..]).unwrap();
    assert_eq!(
        aes.decrypt(Nonce::from_slice(&nonce), &sealed[..]).unwrap(),
        data
    );
    println!(
        "aes-256-gcm {} (tag {})",
        hex(&Sha256::digest(&sealed)),
        hex(&sealed[sealed.len() - 16..])
    );
    let chacha = ChaCha20Poly1305::new_from_slice(&key).unwrap();
    let sealed = chacha.encrypt((&nonce).into(), &data[..]).unwrap();
    assert_eq!(chacha.decrypt((&nonce).into(), &sealed[..]).unwrap(), data);
    println!(
        "chacha20-poly1305 {} (tag {})",
        hex(&Sha256::digest(&sealed)),
        hex(&sealed[sealed.len() - 16..])
    );
    let signer = SigningKey::from_bytes(&key);
    let mut last = None;
    for chunk in data.chunks(64 << 10).take(64) {
        let sig = signer.sign(chunk);
        signer.verifying_key().verify(chunk, &sig).unwrap();
        last = Some(sig);
    }
    println!(
        "ed25519 64 signatures, last {}",
        hex(&last.unwrap().to_bytes())
    );
}
