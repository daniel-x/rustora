// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The client side of `CryptoUtil` and the key file of `LocalPlayerProfile`: the fingerprint and the PEM text of a
//! public key, signatures, and the base64 encoded .NET XML format (`RSA.ToXmlString`) in which OpenRA stores the
//! player's key pair. The outputs match OpenRA's, so the forum and OpenRA servers accept them, and OpenRA and rustora
//! share the key file.

use base64::Engine;
use rsa::rand_core::OsRng;
use rsa::traits::{PrivateKeyParts, PublicKeyParts};
use rsa::{BigUint, Pkcs1v15Sign, RsaPrivateKey};
use sha1::{Digest, Sha1};

/// `CryptoUtil.OIDHeader`: the algorithm identifier of RSA encryption.
const OID_HEADER: [u8; 15] = [0x30, 0xD, 0x6, 0x9, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0xD, 0x1, 0x1, 0x1, 0x5, 0x0];

/// The DER prefix of a SHA-1 digest in a PKCS #1 v1.5 signature.
const SHA1_DIGEST_INFO: [u8; 15] = [
    0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2B, 0x0E, 0x03, 0x02, 0x1A, 0x05, 0x00, 0x04, 0x14,
];

/// The elements of `RSA.ToXmlString(true)`, in its order.
const XML_FIELDS: [&str; 8] = ["Modulus", "Exponent", "P", "Q", "DP", "DQ", "InverseQ", "D"];

fn base64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// `Convert.FromBase64String`, which ignores white space.
fn from_base64(text: &str) -> Result<Vec<u8>, String> {
    let compact: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(compact).map_err(|e| e.to_string())
}

/// `CryptoUtil.PublicKeyFingerprint`: the SHA-1 of the modulus and exponent bytes, in lowercase hex.
pub fn public_key_fingerprint(modulus: &[u8], exponent: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(modulus);
    hasher.update(exponent);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The big endian bytes of `length` without leading zeros.
fn length_bytes(length: usize) -> Vec<u8> {
    (length as u32).to_be_bytes().into_iter().skip_while(|&b| b == 0).collect()
}

/// `CryptoUtil.WriteTLVLength`.
fn write_tlv_length(out: &mut Vec<u8>, length: usize) {
    if length < 0x80 {
        out.push(length as u8);
    } else {
        let bytes = length_bytes(length);
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
}

/// `CryptoUtil.TripletFullLength`.
fn triplet_full_length(data_length: usize) -> usize {
    if data_length < 0x80 {
        2 + data_length
    } else {
        2 + data_length + length_bytes(data_length).len()
    }
}

/// `CryptoUtil.EncodePublicKey`: the DER of a `SubjectPublicKeyInfo`. Like OpenRA, it prefixes the modulus and the
/// exponent with a zero byte, which strict DER does not allow for the exponent.
fn encode_public_key(modulus: &[u8], exponent: &[u8]) -> Vec<u8> {
    let mod_exp_length = triplet_full_length(modulus.len() + 1) + triplet_full_length(exponent.len() + 1);
    let bit_string_length = triplet_full_length(mod_exp_length + 1);
    let sequence_length = triplet_full_length(bit_string_length + OID_HEADER.len());
    let mut out = vec![0x30];
    write_tlv_length(&mut out, sequence_length);
    out.extend(OID_HEADER);
    out.push(0x03);
    write_tlv_length(&mut out, bit_string_length);
    out.push(0);
    out.push(0x30);
    write_tlv_length(&mut out, mod_exp_length);
    for integer in [modulus, exponent] {
        out.push(0x02);
        write_tlv_length(&mut out, integer.len() + 1);
        out.push(0);
        out.extend(integer);
    }
    out
}

/// `CryptoUtil.EncodePEMPublicKey`.
pub fn encode_pem_public_key(modulus: &[u8], exponent: &[u8]) -> String {
    let data = base64(&encode_public_key(modulus, exponent));
    let mut output = String::from("-----BEGIN PUBLIC KEY-----\n");
    for line in data.as_bytes().chunks(64) {
        output.push_str(&String::from_utf8_lossy(line));
        output.push('\n');
    }
    output.push_str("-----END PUBLIC KEY-----");
    output
}

/// `CryptoUtil.Sign`: the base64 PKCS #1 v1.5 signature of the SHA-1 of `data`.
pub fn sign(key: &RsaPrivateKey, data: &str) -> Result<String, String> {
    let hash = Sha1::digest(data.as_bytes());
    let padding = Pkcs1v15Sign {
        hash_len: Some(hash.len()),
        prefix: SHA1_DIGEST_INFO.into(),
    };
    key.sign_with_rng(&mut OsRng, padding, &hash)
        .map(|s| base64(&s))
        .map_err(|e| e.to_string())
}

/// Big endian bytes, with leading zeros up to `length` like the `RSAParameters` of .NET.
fn padded(value: &BigUint, length: usize) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    let mut out = vec![0; length.saturating_sub(bytes.len())];
    out.extend(bytes);
    out
}

/// `RSA.ToXmlString(true)`. D has the length of the modulus, the other private values half of it, as .NET on Windows
/// requires when it reads them.
pub fn private_key_to_xml(key: &RsaPrivateKey) -> Result<String, String> {
    let modulus = key.n().to_bytes_be();
    let half = modulus.len().div_ceil(2);
    let [p, q] = key.primes() else {
        return Err("the key has more than two primes".to_string());
    };
    let inverse_q = key.crt_coefficient().ok_or("the key has no CRT coefficient")?;
    let values = [
        modulus.clone(),
        key.e().to_bytes_be(),
        padded(p, half),
        padded(q, half),
        padded(&(key.d() % (p - 1u32)), half),
        padded(&(key.d() % (q - 1u32)), half),
        padded(&inverse_q, half),
        padded(key.d(), modulus.len()),
    ];
    let mut xml = String::from("<RSAKeyValue>");
    for (name, value) in XML_FIELDS.iter().zip(values) {
        xml.push_str(&format!("<{name}>{}</{name}>", base64(&value)));
    }
    xml.push_str("</RSAKeyValue>");
    Ok(xml)
}

fn xml_value(xml: &str, name: &str) -> Result<Option<BigUint>, String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let Some(start) = xml.find(&open).map(|i| i + open.len()) else {
        return Ok(None);
    };
    let end = xml[start..].find(&close).ok_or_else(|| format!("`{open}` has no end"))?;
    Ok(Some(BigUint::from_bytes_be(&from_base64(&xml[start..start + end])?)))
}

/// `RSA.FromXmlString` of a private key.
pub fn private_key_from_xml(xml: &str) -> Result<RsaPrivateKey, String> {
    let required = |name| xml_value(xml, name)?.ok_or_else(|| format!("the key has no {name}"));
    let primes = match (xml_value(xml, "P")?, xml_value(xml, "Q")?) {
        (Some(p), Some(q)) => vec![p, q],
        _ => Vec::new(),
    };
    RsaPrivateKey::from_components(required("Modulus")?, required("Exponent")?, required("D")?, primes).map_err(|e| e.to_string())
}

/// The content of a key file: the base64 of the ASCII of the XML key.
pub fn encode_key_file(key: &RsaPrivateKey) -> Result<String, String> {
    Ok(base64(private_key_to_xml(key)?.as_bytes()))
}

/// Reads the content of a key file.
pub fn decode_key_file(text: &str) -> Result<RsaPrivateKey, String> {
    let xml = String::from_utf8(from_base64(text)?).map_err(|e| e.to_string())?;
    private_key_from_xml(&xml)
}

/// A new key pair of `bits` bits.
pub fn generate_key(bits: usize) -> Result<RsaPrivateKey, String> {
    RsaPrivateKey::new(&mut OsRng, bits).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::RsaPublicKey;

    /// The start of the DER of a 2048 bit key in OpenRA's encoding, as the forum stores it.
    const FORUM_KEY_PREFIX: &str = "MIIBIzANBgkqhkiG9w0BAQEFAAOCARAAMIIBCwKCAQEA";

    #[test]
    fn pem_of_a_2048_bit_key_matches_openra() {
        let mut modulus = vec![0xA5; 256];
        modulus[0] = 0xC3;
        let pem = encode_pem_public_key(&modulus, &[1, 0, 1]);
        let mut lines = pem.lines();
        assert_eq!(lines.next(), Some("-----BEGIN PUBLIC KEY-----"));
        assert!(lines.next().unwrap().starts_with(FORUM_KEY_PREFIX));
        assert_eq!(pem.lines().last(), Some("-----END PUBLIC KEY-----"));
        assert!(pem.lines().all(|l| l.len() <= 64));
        let der = encode_public_key(&modulus, &[1, 0, 1]);
        assert_eq!(der.len(), 4 + 0x123);
        assert!(der.ends_with(&[0x02, 0x04, 0x00, 0x01, 0x00, 0x01]));
        assert_eq!(&der[33..], [&modulus[..], &[0x02, 0x04, 0x00, 0x01, 0x00, 0x01]].concat());
    }

    #[test]
    fn fingerprint_hashes_modulus_and_exponent() {
        assert_eq!(public_key_fingerprint(b"ab", b"c"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn key_file_round_trip_keeps_the_key() {
        let key = generate_key(512).unwrap();
        let text = encode_key_file(&key).unwrap();
        assert!(!text.contains('\n'));
        let back = decode_key_file(&format!("{text}\n")).unwrap();
        assert_eq!(back, key);
    }

    #[test]
    fn xml_has_the_lengths_of_dotnet() {
        let key = generate_key(512).unwrap();
        let xml = private_key_to_xml(&key).unwrap();
        assert!(xml.starts_with("<RSAKeyValue><Modulus>"));
        let length = |name: &str| {
            let (open, close) = (format!("<{name}>"), format!("</{name}>"));
            let start = xml.find(&open).unwrap() + open.len();
            let end = start + xml[start..].find(&close).unwrap();
            from_base64(&xml[start..end]).unwrap().len()
        };
        assert_eq!(length("Modulus"), 64);
        assert_eq!(length("D"), 64);
        for name in ["P", "Q", "DP", "DQ", "InverseQ"] {
            assert_eq!(length(name), 32, "{name}");
        }
    }

    #[test]
    fn signature_verifies_with_the_public_key() {
        let key = generate_key(512).unwrap();
        let signature = from_base64(&sign(&key, "token").unwrap()).unwrap();
        let hash = Sha1::digest(b"token");
        let padding = || Pkcs1v15Sign {
            hash_len: Some(20),
            prefix: SHA1_DIGEST_INFO.into(),
        };
        let public = RsaPublicKey::from(&key);
        assert!(public.verify(padding(), &hash, &signature).is_ok());
        assert!(public.verify(padding(), &Sha1::digest(b"other"), &signature).is_err());
    }
}
