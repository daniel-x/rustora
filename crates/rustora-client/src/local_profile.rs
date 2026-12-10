// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Port of `LocalPlayerProfile`: the player's key pair, which links the client to a forum account. The key file is
//! OpenRA's, `player.oraid` in the support directory, so OpenRA and rustora use the same account. Key generation and
//! the profile request run on threads; the user interface polls [`LocalPlayerProfile::state`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rsa::RsaPrivateKey;
use rsa::traits::PublicKeyParts;
use rustora_core::miniyaml::MiniYaml;

use crate::crypto_util;
use crate::player_profile::{PlayerProfile, load_profile};

/// `LocalPlayerProfile.AuthKeySize`.
const AUTH_KEY_SIZE: usize = 2048;

/// `LocalPlayerProfile.LinkState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkState {
    Uninitialized,
    GeneratingKeys,
    Unlinked,
    CheckingLink,
    ConnectionFailed,
    Linked,
}

struct Inner {
    state: LinkState,
    key: Option<RsaPrivateKey>,
    fingerprint: Option<String>,
    public_key: Option<String>,
    profile_data: Option<PlayerProfile>,
    /// Counts the key changes, so that a thread does not apply its result to a newer key.
    generation: u64,
}

impl Inner {
    fn set_key(&mut self, key: RsaPrivateKey) {
        let (modulus, exponent) = (key.n().to_bytes_be(), key.e().to_bytes_be());
        self.public_key = Some(crypto_util::encode_pem_public_key(&modulus, &exponent));
        self.fingerprint = Some(crypto_util::public_key_fingerprint(&modulus, &exponent));
        self.key = Some(key);
        self.state = LinkState::Unlinked;
        self.generation += 1;
    }
}

/// The local player's key pair and forum profile.
pub struct LocalPlayerProfile {
    file_path: PathBuf,
    profile_url: String,
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for LocalPlayerProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPlayerProfile")
            .field("file_path", &self.file_path)
            .field("state", &self.state())
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
fn write_private(path: &Path, data: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(data.as_bytes())
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &str) -> std::io::Result<()> {
    rustora_core::disk::write(path, data)
}

/// The outcome of a profile request: the new state and the profile of a linked key.
fn link_result(answer: Result<Vec<u8>, String>, url: &str) -> (LinkState, Option<PlayerProfile>) {
    let text = match answer {
        Ok(body) => String::from_utf8_lossy(&body).into_owned(),
        Err(e) => {
            log::debug!("Failed to parse player data result with exception: {e}");
            return (LinkState::ConnectionFailed, None);
        }
    };
    match MiniYaml::from_str(&text, url, true).map(|nodes| nodes.into_iter().next()) {
        Ok(Some(node)) if node.key == "Player" => (LinkState::Linked, Some(load_profile(&node.value))),
        Ok(Some(_)) => (LinkState::Unlinked, None),
        Ok(None) => {
            log::debug!("Failed to parse player data result: the answer of {url} is empty");
            (LinkState::ConnectionFailed, None)
        }
        Err(e) => {
            log::debug!("Failed to parse player data result with exception: {e}");
            (LinkState::ConnectionFailed, None)
        }
    }
}

impl LocalPlayerProfile {
    /// Loads the key pair from `file_path` if the file exists. `profile_url` is `PlayerDatabase.Profile`, to which the
    /// fingerprint is appended.
    pub fn new(file_path: PathBuf, profile_url: &str) -> LocalPlayerProfile {
        let mut inner = Inner {
            state: LinkState::Uninitialized,
            key: None,
            fingerprint: None,
            public_key: None,
            profile_data: None,
            generation: 0,
        };
        if rustora_core::disk::is_file(&file_path) {
            match rustora_core::disk::read_to_string(&file_path)
                .map_err(|e| e.to_string())
                .and_then(|text| crypto_util::decode_key_file(&text))
            {
                Ok(key) => inner.set_key(key),
                Err(e) => log::warn!("Failed to load player keypair from `{}`: {e}", file_path.display()),
            }
        }
        LocalPlayerProfile {
            file_path,
            profile_url: profile_url.to_string(),
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    pub fn state(&self) -> LinkState {
        lock(&self.inner).state
    }

    pub fn fingerprint(&self) -> Option<String> {
        lock(&self.inner).fingerprint.clone()
    }

    /// The public key in PEM, which the player registers on the forum.
    pub fn public_key(&self) -> Option<String> {
        lock(&self.inner).public_key.clone()
    }

    pub fn profile_data(&self) -> Option<PlayerProfile> {
        lock(&self.inner).profile_data.clone()
    }

    /// `RefreshPlayerData`: asks the player database whether the key is linked. Returns false without a request when
    /// there is no key or a request or key generation runs.
    pub fn refresh_player_data(&self) -> bool {
        let (generation, url) = {
            let mut inner = lock(&self.inner);
            if !matches!(inner.state, LinkState::Unlinked | LinkState::Linked | LinkState::ConnectionFailed) {
                return false;
            }
            let Some(fingerprint) = inner.fingerprint.clone() else {
                return false;
            };
            inner.state = LinkState::CheckingLink;
            (inner.generation, format!("{}{fingerprint}", self.profile_url))
        };
        let shared = self.inner.clone();
        let file_path = self.file_path.clone();
        rustora_core::task::spawn("player profile", move || {
            let (state, profile) = link_result(rustora_net::web::get_bytes(&url), &url);
            let mut inner = lock(&shared);
            if inner.generation != generation {
                return;
            }
            if profile.as_ref().is_some_and(|p| p.key_revoked) {
                log::debug!("Revoking key with fingerprint {}", inner.fingerprint.as_deref().unwrap_or_default());
                delete_keypair(&mut inner, &file_path);
                return;
            }
            inner.state = state;
            inner.profile_data = profile;
        });
        true
    }

    /// `GenerateKeypair`: creates a key pair on a thread and writes it to the key file.
    pub fn generate_keypair(&self) {
        let generation = {
            let mut inner = lock(&self.inner);
            if inner.state != LinkState::Uninitialized {
                return;
            }
            inner.state = LinkState::GeneratingKeys;
            inner.generation += 1;
            inner.generation
        };
        let shared = self.inner.clone();
        let file_path = self.file_path.clone();
        rustora_core::task::spawn("player profile", move || {
            let result = crypto_util::generate_key(AUTH_KEY_SIZE).and_then(|key| {
                let text = crypto_util::encode_key_file(&key)?;
                write_private(&file_path, &text).map_err(|e| format!("{}: {e}", file_path.display()))?;
                Ok(key)
            });
            let mut inner = lock(&shared);
            if inner.generation != generation {
                return;
            }
            match result {
                Ok(key) => inner.set_key(key),
                Err(e) => {
                    log::warn!("Failed to generate keypair: {e}");
                    inner.state = LinkState::Uninitialized;
                }
            }
        });
    }

    /// `DeleteKeypair`: deletes the key file and forgets the key.
    pub fn delete_keypair(&self) {
        delete_keypair(&mut lock(&self.inner), &self.file_path);
    }

    /// `Sign`: the signature of `data`, if the key is or may be linked. While the link is unknown it signs anyway; the
    /// server rejects the signature if the key is not linked.
    pub fn sign(&self, data: &str) -> Option<String> {
        let inner = lock(&self.inner);
        if inner.state <= LinkState::Unlinked {
            return None;
        }
        let key = inner.key.as_ref()?;
        crypto_util::sign(key, data)
            .inspect_err(|e| log::warn!("String signing failed: {e}"))
            .ok()
    }
}

fn delete_keypair(inner: &mut Inner, file_path: &Path) {
    if let Err(e) = rustora_core::disk::remove_file(file_path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("Key deletion failed: {}: {e}", file_path.display());
    }
    inner.state = LinkState::Uninitialized;
    inner.key = None;
    inner.fingerprint = None;
    inner.public_key = None;
    inner.profile_data = None;
    inner.generation += 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustora-local-profile-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("player.oraid")
    }

    #[test]
    fn loads_the_key_file_and_signs_only_when_linked() {
        let path = temp_file("load");
        let key = crypto_util::generate_key(512).unwrap();
        std::fs::write(&path, crypto_util::encode_key_file(&key).unwrap()).unwrap();
        let profile = LocalPlayerProfile::new(path.clone(), "http://127.0.0.1:9/");
        assert_eq!(profile.state(), LinkState::Unlinked);
        let fingerprint = profile.fingerprint().unwrap();
        assert_eq!(fingerprint.len(), 40);
        assert!(profile.public_key().unwrap().starts_with("-----BEGIN PUBLIC KEY-----\n"));
        assert_eq!(profile.sign("token"), None);
        lock(&profile.inner).state = LinkState::Linked;
        assert!(profile.sign("token").is_some());
        profile.delete_keypair();
        assert_eq!(profile.state(), LinkState::Uninitialized);
        assert!(!path.exists());
        assert_eq!(profile.fingerprint(), None);
    }

    #[test]
    fn a_broken_key_file_leaves_the_profile_uninitialized() {
        let path = temp_file("broken");
        std::fs::write(&path, "not a key").unwrap();
        let profile = LocalPlayerProfile::new(path.clone(), "http://127.0.0.1:9/");
        assert_eq!(profile.state(), LinkState::Uninitialized);
        assert!(!profile.refresh_player_data());
        assert!(path.exists());
    }

    #[test]
    fn link_result_tells_linked_unlinked_and_failed_apart() {
        let linked = link_result(Ok(b"Player:\n\tProfileName: someone\n".to_vec()), "u");
        assert_eq!(linked.0, LinkState::Linked);
        assert_eq!(linked.1.unwrap().profile_name, "someone");
        assert_eq!(link_result(Ok(b"Error: No profile data\n".to_vec()), "u").0, LinkState::Unlinked);
        assert_eq!(link_result(Ok(Vec::new()), "u").0, LinkState::ConnectionFailed);
        assert_eq!(link_result(Err("timeout".into()), "u").0, LinkState::ConnectionFailed);
    }
}
