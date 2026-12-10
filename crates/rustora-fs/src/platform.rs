// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

use std::path::{Path, PathBuf};

/// Engine, support and binary directories used to resolve `^EngineDir`, `^SupportDir` and `^BinDir`.
#[derive(Clone, Debug)]
pub struct Platform {
    pub engine_dir: PathBuf,
    pub support_dir: PathBuf,
    pub bin_dir: PathBuf,
}

impl Platform {
    pub fn new(engine_dir: impl Into<PathBuf>, support_dir: impl Into<PathBuf>) -> Self {
        let engine_dir = engine_dir.into();
        let support_dir = support_dir.into();
        crate::assets::register_overlay(&engine_dir, &support_dir);
        Platform {
            bin_dir: engine_dir.clone(),
            engine_dir,
            support_dir,
        }
    }

    /// The default support directory of OpenRA on this OS, so content installed by OpenRA is found.
    pub fn default_support_dir() -> PathBuf {
        if cfg!(windows) {
            std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default().join("OpenRA")
        } else if cfg!(target_os = "macos") {
            home_dir().join("Library/Application Support/OpenRA")
        } else {
            let xdg = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir().join(".config"));
            let legacy = home_dir().join(".openra");
            if rustora_core::disk::is_dir(&legacy) {
                legacy
            } else {
                xdg.join("openra")
            }
        }
    }

    /// `Platform.BinDir` as the default engine directory: the first of [`Platform::engine_dir_candidates`] that holds
    /// the RA mod, or `None`.
    pub fn find_engine_dir() -> Option<PathBuf> {
        Self::engine_dir_candidates()
            .into_iter()
            .find(|d| rustora_core::disk::is_file(d.join("mods/ra/mod.yaml")))
    }

    /// The directories [`Platform::find_engine_dir`] searches for the RA mod: the executable's directory,
    /// `../share/rustora` (installed layout) and `../Resources` (macOS app bundle), and then for a build in a source
    /// checkout each directory beside the executable's ancestors, which finds the `data` directory of the checkout.
    pub fn engine_dir_candidates() -> Vec<PathBuf> {
        let bin = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let mut candidates = vec![bin.clone(), bin.join("../share/rustora"), bin.join("../Resources")];
        for ancestor in bin.ancestors().skip(1) {
            let Ok(entries) = rustora_core::disk::read_dir_sorted(ancestor) else {
                continue;
            };
            let dirs = entries.into_iter().filter(|p| rustora_core::disk::is_dir(p));
            candidates.extend(dirs);
        }
        candidates
    }

    /// `Platform.SupportDir` of `InitializeSupportDir`: a `Support` directory in the engine directory if it exists,
    /// else the default user support directory.
    pub fn user_support_dir(engine_dir: &Path) -> PathBuf {
        let local = engine_dir.join("Support");
        if rustora_core::disk::is_dir(&local) {
            local
        } else {
            Self::default_support_dir()
        }
    }

    /// Port of `Platform.ResolvePath`: expands the directory tokens, keeps everything else.
    pub fn resolve_path(&self, path: &str) -> String {
        let path = path.trim_end_matches([' ', '\t']);
        let dir = |p: &Path| p.to_string_lossy().trim_end_matches(['/', '\\']).to_string() + std::path::MAIN_SEPARATOR_STR;
        match path {
            "^SupportDir" => return dir(&self.support_dir),
            "^EngineDir" => return dir(&self.engine_dir),
            "^BinDir" => return dir(&self.bin_dir),
            _ => {}
        }
        for (token, base) in [
            ("^SupportDir|", &self.support_dir),
            ("^EngineDir|", &self.engine_dir),
            ("^BinDir|", &self.bin_dir),
        ] {
            if let Some(rest) = path.strip_prefix(token) {
                return dir(base) + rest;
            }
        }
        path.to_string()
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}
