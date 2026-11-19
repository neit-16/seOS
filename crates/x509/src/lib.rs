//! A self-signed X.509 v3 certificate for an ECDSA P-256 key (`httpd --tls`), in DER
//! (RFC 5280). Only what a TLS server certificate needs: subject = issuer = a common name,
//! validity, the public key, subject alternative names (DNS names and IP addresses), key usage
//! (digital signature) and extended key usage (server authentication). The caller signs.
//!
//! P-256, not Ed25519 (the plan's first idea): browsers do not accept Ed25519
//! certificates for TLS.
#![no_std]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::net::IpAddr;

/// DER: tag, length, contents.
fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = body.len();
    if n < 0x80 {
        out.push(n as u8);
    } else {
        let bytes = n.to_be_bytes();
        let skip = bytes.iter().take_while(|&&b| b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(body);
    out
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

/// An OID from its arcs.
fn oid(arcs: &[u64]) -> Vec<u8> {
    let mut body = vec![(arcs[0] * 40 + arcs[1]) as u8];
    for &a in &arcs[2..] {
        let mut chunk = vec![(a & 0x7f) as u8];
        let mut v = a >> 7;
        while v > 0 {
            chunk.push(0x80 | (v & 0x7f) as u8);
            v >>= 7;
        }
        chunk.reverse();
        body.extend_from_slice(&chunk);
    }
    tlv(0x06, &body)
}

/// A positive INTEGER from big-endian bytes.
fn integer(bytes: &[u8]) -> Vec<u8> {
    let skip = bytes
        .iter()
        .take_while(|&&b| b == 0)
        .count()
        .min(bytes.len() - 1);
    let mut body = Vec::new();
    if bytes[skip] & 0x80 != 0 {
        body.push(0);
    }
    body.extend_from_slice(&bytes[skip..]);
    tlv(0x02, &body)
}

/// A BIT STRING with no unused bits.
fn bits(bytes: &[u8]) -> Vec<u8> {
    tlv(0x03, &[&[0u8][..], bytes].concat())
}

/// The civil date of a Unix time (UTC): year, month, day, hour, minute, second.
pub fn civil(t: u64) -> (u64, u64, u64, u64, u64, u64) {
    let (days, rem) = (t / 86_400, t % 86_400);
    // Howard Hinnant's days_from_civil, inverted.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m, d, rem / 3600, rem / 60 % 60, rem % 60)
}

/// UTCTime before 2050, GeneralizedTime from then (RFC 5280, 4.1.2.5).
fn time(t: u64) -> Vec<u8> {
    let (y, mo, d, h, mi, s) = civil(t);
    let text = if y < 2050 {
        alloc::format!("{:02}{mo:02}{d:02}{h:02}{mi:02}{s:02}Z", y % 100)
    } else {
        alloc::format!("{y:04}{mo:02}{d:02}{h:02}{mi:02}{s:02}Z")
    };
    tlv(if y < 2050 { 0x17 } else { 0x18 }, text.as_bytes())
}

const ECDSA_SHA256: &[u64] = &[1, 2, 840, 10045, 4, 3, 2];

pub struct Params<'a> {
    pub common_name: &'a str,
    pub dns_names: &'a [&'a str],
    pub ips: &'a [IpAddr],
    /// 16 random bytes.
    pub serial: [u8; 16],
    /// Unix times.
    pub not_before: u64,
    pub not_after: u64,
    /// The uncompressed P-256 point (65 bytes, `04 || x || y`).
    pub public_key: &'a [u8],
}

/// The part that is signed (`TBSCertificate`).
pub fn tbs(p: &Params) -> Vec<u8> {
    let alg = seq(&[&oid(ECDSA_SHA256)]);
    let name = seq(&[&tlv(
        0x31,
        &seq(&[&oid(&[2, 5, 4, 3]), &tlv(0x0c, p.common_name.as_bytes())]),
    )]);
    let spki = seq(&[
        &seq(&[
            &oid(&[1, 2, 840, 10045, 2, 1]),
            &oid(&[1, 2, 840, 10045, 3, 1, 7]),
        ]),
        &bits(p.public_key),
    ]);
    let mut names = Vec::new();
    for n in p.dns_names {
        names.extend_from_slice(&tlv(0x82, n.as_bytes()));
    }
    for ip in p.ips {
        let raw: Vec<u8> = match ip {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        };
        names.extend_from_slice(&tlv(0x87, &raw));
    }
    let san = seq(&[&oid(&[2, 5, 29, 17]), &tlv(0x04, &tlv(0x30, &names))]);
    // keyUsage, critical: digitalSignature (bit 0).
    let key_usage = seq(&[
        &oid(&[2, 5, 29, 15]),
        &tlv(0x01, &[0xff]),
        &tlv(0x04, &tlv(0x03, &[7, 0x80])),
    ]);
    let eku = seq(&[
        &oid(&[2, 5, 29, 37]),
        &tlv(0x04, &seq(&[&oid(&[1, 3, 6, 1, 5, 5, 7, 3, 1])])),
    ]);
    let mut serial = p.serial;
    serial[0] &= 0x7f; // positive, and at most 20 bytes
    serial[0] |= 0x40; // no leading zero byte
    seq(&[
        &tlv(0xa0, &integer(&[2])),
        &integer(&serial),
        &alg,
        &name,
        &seq(&[&time(p.not_before), &time(p.not_after)]),
        &name,
        &spki,
        &tlv(0xa3, &seq(&[&san, &key_usage, &eku])),
    ])
}

/// The whole certificate: `tbs` and its ECDSA-SHA256 signature (ASN.1 DER, as ring makes it).
pub fn certificate(tbs: &[u8], signature: &[u8]) -> Vec<u8> {
    seq(&[tbs, &seq(&[&oid(ECDSA_SHA256)]), &bits(signature)])
}

/// PEM text of DER bytes.
pub fn pem(label: &str, der: &[u8]) -> alloc::string::String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = alloc::format!("-----BEGIN {label}-----\n");
    let mut line = 0;
    for chunk in der.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            let c = if i <= chunk.len() {
                B64[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            };
            text.push(c);
        }
        line += 4;
        if line == 64 {
            text.push('\n');
            line = 0;
        }
    }
    if line > 0 {
        text.push('\n');
    }
    text.push_str(&alloc::format!("-----END {label}-----\n"));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{self, EcdsaKeyPair, KeyPair};

    #[test]
    fn der_pieces() {
        assert_eq!(
            oid(&[1, 2, 840, 10045, 2, 1]),
            [6, 7, 0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1]
        );
        assert_eq!(integer(&[0, 0, 0x80]), [2, 2, 0, 0x80]);
        assert_eq!(integer(&[0]), [2, 1, 0]);
        assert_eq!(tlv(4, &[0; 200])[..3], [4, 0x81, 200]);
        assert_eq!(tlv(4, &[0; 300])[..4], [4, 0x82, 1, 44]);
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(1_794_873_600), (2026, 11, 17, 0, 0, 0));
        assert_eq!(civil(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(time(1_794_873_600), tlv(0x17, b"261117000000Z"));
        assert_eq!(time(2_524_608_000), tlv(0x18, b"20500101000000Z"));
        assert_eq!(
            pem("X", b"hello"),
            "-----BEGIN X-----\naGVsbG8=\n-----END X-----\n"
        );
    }

    #[test]
    fn signed_certificate_checks() {
        let rng = SystemRandom::new();
        let alg = &signature::ECDSA_P256_SHA256_ASN1_SIGNING;
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
        let ips = ["127.0.0.1".parse().unwrap(), "fe80::1".parse().unwrap()];
        let p = Params {
            common_name: "seOS httpd",
            dns_names: &["localhost", "seos.local"],
            ips: &ips,
            serial: [0xab; 16],
            not_before: 1_794_873_600,
            not_after: 1_794_873_600 + 397 * 86_400,
            public_key: key.public_key().as_ref(),
        };
        let tbs = tbs(&p);
        let sig = key.sign(&rng, &tbs).unwrap();
        let cert = certificate(&tbs, sig.as_ref());
        // The signature verifies with the certificate's own key.
        signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, p.public_key)
            .verify(&tbs, sig.as_ref())
            .unwrap();
        assert_eq!(cert[0], 0x30);
        // The host's openssl, if any, reads it back.
        let dir = std::env::temp_dir().join(format!("x509-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("c.pem");
        std::fs::write(&file, pem("CERTIFICATE", &cert)).unwrap();
        if let Ok(out) = std::process::Command::new("openssl")
            .args(["x509", "-noout", "-text", "-in"])
            .arg(&file)
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                text.contains("DNS:localhost, DNS:seos.local, IP Address:127.0.0.1"),
                "{text}"
            );
            assert!(text.contains("TLS Web Server Authentication"), "{text}");
            assert!(text.contains("Nov 17 00:00:00 2026 GMT"), "{text}");
            // Its signature checks as self-signed.
            let v = std::process::Command::new("openssl")
                .args(["verify", "-CAfile"])
                .arg(&file)
                .arg(&file)
                .output()
                .unwrap();
            let msg = String::from_utf8_lossy(&v.stdout);
            assert!(
                msg.contains("OK") || String::from_utf8_lossy(&v.stderr).contains("expired"),
                "{msg}{}",
                String::from_utf8_lossy(&v.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    extern crate std;
    use alloc::format;
    use std::string::String;
}
