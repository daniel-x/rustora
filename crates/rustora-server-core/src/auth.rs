// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Player authentication: a client signs the server's token with its forum key, the server checks the signature
//! with the public key of the player database (`Server.ValidateClient`, `CryptoUtil.VerifySignature`).

use base64::Engine;
use rsa::{BigUint, Pkcs1v15Sign, RsaPublicKey};
use rustora_core::fieldloader::load;
use rustora_core::miniyaml::MiniYaml;
use rustora_derive::FieldLoad;
use sha1::{Digest, Sha1};

/// `PlayerProfile`.
#[derive(Clone, Debug, Default, FieldLoad)]
pub struct PlayerProfile {
    pub fingerprint: Option<String>,
    pub public_key: Option<String>,
    pub key_revoked: bool,
    #[field(name = "ProfileID")]
    pub profile_id: i32,
    pub profile_name: Option<String>,
    pub profile_rank: Option<String>,
}

/// Reads the DER of a `SubjectPublicKeyInfo` like `CryptoUtil.DecodePEMPublicKey`, which does not check the encoding
/// of the integers. OpenRA prefixes the exponent with a zero byte, which strict DER parsers reject.
struct DerReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> DerReader<'a> {
    fn bytes(&mut self, count: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(count)
            .filter(|&e| e <= self.data.len())
            .ok_or("the key is too short")?;
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.bytes(1)?[0])
    }

    /// The tag `tag` and its length.
    fn header(&mut self, tag: u8) -> Result<usize, String> {
        let found = self.byte()?;
        if found != tag {
            return Err(format!("the key has tag {found:#04x} where {tag:#04x} belongs"));
        }
        let first = self.byte()?;
        if first < 0x80 {
            return Ok(first as usize);
        }
        let count = (first & 0x7F) as usize;
        if count > 4 {
            return Err("the key has an invalid length".to_string());
        }
        Ok(self.bytes(count)?.iter().fold(0, |length, &b| (length << 8) | b as usize))
    }

    fn integer(&mut self) -> Result<BigUint, String> {
        let length = self.header(0x02)?;
        Ok(BigUint::from_bytes_be(self.bytes(length)?))
    }
}

/// `CryptoUtil.DecodePEMPublicKey`.
pub fn decode_pem_public_key(pem: &str) -> Result<RsaPublicKey, String> {
    let body: String = pem
        .lines()
        .filter(|l| !l.trim_start().starts_with("-----"))
        .flat_map(|l| l.chars().filter(|c| !c.is_ascii_whitespace()))
        .collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body).map_err(|e| e.to_string())?;
    let mut reader = DerReader { data: &der, pos: 0 };
    reader.header(0x30)?;
    let algorithm = reader.header(0x30)?;
    reader.bytes(algorithm)?;
    reader.header(0x03)?;
    reader.byte()?;
    reader.header(0x30)?;
    let modulus = reader.integer()?;
    let exponent = reader.integer()?;
    RsaPublicKey::new(modulus, exponent).map_err(|e| e.to_string())
}

/// `CryptoUtil.VerifySignature` of a PEM key given in base64.
pub fn verify_signature(public_key: &str, data: &str, signature: &str) -> Result<bool, String> {
    let engine = base64::engine::general_purpose::STANDARD;
    let pem = engine.decode(public_key.trim()).map_err(|e| e.to_string())?;
    let pem = String::from_utf8(pem).map_err(|e| e.to_string())?;
    let key = decode_pem_public_key(&pem)?;
    let signature = engine.decode(signature.trim()).map_err(|e| e.to_string())?;
    let hash = Sha1::digest(data.as_bytes());
    Ok(key.verify(Pkcs1v15Sign::new::<Sha1>(), &hash, &signature).is_ok())
}

/// The profile of a client whose signature of `token` is valid under the key of the database answer `yaml`.
pub fn check_profile(yaml: &str, token: &str, signature: &str) -> Result<PlayerProfile, String> {
    let nodes = MiniYaml::from_str(yaml, "player profile", true).map_err(|e| e.to_string())?;
    let first = nodes.first().ok_or("empty profile")?;
    if first.key != "Player" {
        return Err(format!("invalid server response: `{}` is not `Player`", first.key));
    }
    let profile: PlayerProfile = load(&first.value).map_err(|e| e.to_string())?;
    if profile.key_revoked {
        return Err("key revoked".to_string());
    }
    let key = profile.public_key.as_deref().ok_or("profile has no public key")?;
    if verify_signature(key, token, signature)? {
        Ok(profile)
    } else {
        Err("signature verification failed".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::RsaPrivateKey;
    use rsa::pkcs8::{EncodePublicKey, LineEnding};

    /// A database answer for a new key, and the key.
    fn profile_yaml(revoked: bool) -> (String, RsaPrivateKey) {
        let key = RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
        let pem = key.to_public_key().to_public_key_pem(LineEnding::LF).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(pem);
        let yaml = format!(
            "Player:\n\tFingerprint: abc\n\tPublicKey: {encoded}\n\tKeyRevoked: {revoked}\n\tProfileID: 42\n\tProfileName: Tester\n"
        );
        (yaml, key)
    }

    fn sign(key: &RsaPrivateKey, data: &str) -> String {
        let hash = Sha1::digest(data.as_bytes());
        let signature = key.sign(Pkcs1v15Sign::new::<Sha1>(), &hash).unwrap();
        base64::engine::general_purpose::STANDARD.encode(signature)
    }

    #[test]
    fn valid_signature_is_accepted() {
        let (yaml, key) = profile_yaml(false);
        let profile = check_profile(&yaml, "token", &sign(&key, "token")).unwrap();
        assert_eq!(profile.profile_id, 42);
    }

    #[test]
    fn signature_of_other_data_is_rejected() {
        let (yaml, key) = profile_yaml(false);
        assert!(check_profile(&yaml, "token", &sign(&key, "other")).is_err());
    }

    #[test]
    fn revoked_key_is_rejected() {
        let (yaml, key) = profile_yaml(true);
        assert!(check_profile(&yaml, "token", &sign(&key, "token")).is_err());
    }

    #[test]
    fn key_in_openra_encoding_is_accepted() {
        use rsa::traits::PublicKeyParts;
        use rustora_client::crypto_util;
        let key = crypto_util::generate_key(1024).unwrap();
        let pem = crypto_util::encode_pem_public_key(&key.n().to_bytes_be(), &key.e().to_bytes_be());
        assert!(
            rsa::pkcs8::DecodePublicKey::from_public_key_pem(pem.as_str())
                .map(|k: RsaPublicKey| k)
                .is_err()
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(&pem);
        let yaml = format!("Player:\n\tPublicKey: {encoded}\n\tProfileID: 7\n");
        let signature = crypto_util::sign(&key, "token").unwrap();
        assert_eq!(check_profile(&yaml, "token", &signature).unwrap().profile_id, 7);
        assert!(check_profile(&yaml, "other", &signature).is_err());
        assert!(decode_pem_public_key(&pem.replace("-----END PUBLIC KEY-----", "")[..80]).is_err());
    }

    #[test]
    fn other_answers_are_rejected() {
        assert!(check_profile("Error:\n\tMessage: x\n", "t", "s").is_err());
    }
}
