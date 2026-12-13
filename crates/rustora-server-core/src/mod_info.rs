// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The mod as the server holds it: the mod data, the lobby rules of `rustora_game::lobby_rules` and the map
//! cache of the server. The map cache scans the map folders only when it needs a map it does not know yet, so a
//! dependent server that is told the package of its initial map starts without a scan.

use rustora_core::hash::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use rustora_core::hash::IndexMap;
use rustora_core::miniyaml::{MiniYaml, MiniYamlNode, nodes_to_string};
use rustora_fs::{Package, Platform};
use rustora_game::fluent::MessageArg;
pub use rustora_game::lobby_rules::{GameSpeed, MAP_STATUS_UNSAFE_CUSTOM_RULES, MapInfo};
use rustora_game::lobby_rules::{MAP_STATUS_INCOMPATIBLE, ModLobbyRules, custom_rules_error};
use rustora_game::map::MapPackage;
use rustora_game::map_folders::map_folders;
use rustora_game::moddata::ModData;

/// A map of the map cache without its package, which is opened again when the map's rules are needed, so that the
/// packages of all maps, mostly zip files held in memory, do not stay loaded.
struct MapEntry {
    /// The index of the map folder in `map_folders`.
    folder: usize,
    /// The entry of the package in the folder.
    entry: String,
    /// The file name of the package.
    file_name: String,
    /// `Visibility` of map.yaml.
    visibility: Option<String>,
}

impl MapEntry {
    fn new(folder: usize, entry: String, package: &dyn Package, map: &MapPackage) -> MapEntry {
        MapEntry {
            folder,
            entry,
            file_name: Path::new(package.name())
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default(),
            visibility: map.section("Visibility").map(|v| v.value_str().to_string()),
        }
    }

    /// The package and the map, read again.
    fn open(&self, data: &ModData) -> Option<(Arc<dyn Package>, MapPackage)> {
        let folder = map_folders(data).into_iter().nth(self.folder)?;
        let package = folder.package.open_package(&self.entry, &data.file_system)?;
        let map = MapPackage::load(package.clone()).ok()?;
        Some((package, map))
    }
}

/// The loaded mod, like `ModData` with its `MapCache`.
pub struct ServerMod {
    pub data: ModData,
    pub rules: ModLobbyRules,
    maps: IndexMap<String, MapEntry>,
    infos: HashMap<String, Rc<MapInfo>>,
    scanned: bool,
}

/// The maps of the map folders of the mod, each folder in name order.
fn scan_maps(data: &ModData) -> IndexMap<String, MapEntry> {
    let mut maps = IndexMap::default();
    for (index, folder) in map_folders(data).into_iter().enumerate() {
        let mut entries = folder.package.contents();
        entries.sort();
        for entry in entries {
            let Some(package) = folder.package.open_package(&entry, &data.file_system) else {
                continue;
            };
            if let Ok(map) = MapPackage::load(package.clone()) {
                let uid = map.uid.clone();
                maps.entry(uid)
                    .or_insert_with(|| MapEntry::new(index, entry, package.as_ref(), &map));
            }
        }
    }
    maps
}

/// The uid and the map at the package path `path` inside one of the map folders of the mod.
fn load_map_package(data: &ModData, path: &str) -> Option<(String, MapEntry)> {
    let path = std::fs::canonicalize(path).ok()?;
    map_folders(data).into_iter().enumerate().find_map(|(index, folder)| {
        let folder_path = std::fs::canonicalize(folder.package.name()).ok()?;
        let entry = path.strip_prefix(folder_path).ok()?.to_str()?;
        let package = folder.package.open_package(entry, &data.file_system)?;
        let map = MapPackage::load(package.clone()).ok()?;
        Some((map.uid.clone(), MapEntry::new(index, entry.to_string(), package.as_ref(), &map)))
    })
}

impl ServerMod {
    /// Loads the mod `mod_id`. `map_packages` are the package paths of maps that are known before the map folders
    /// are scanned.
    pub fn load(engine: &Path, support: &str, mod_id: &str, map_packages: &[String]) -> Result<ServerMod, String> {
        let data = ModData::load(Platform::new(engine, support), mod_id).map_err(|e| e.to_string())?;
        let rules = ModLobbyRules::load(&data)?;
        let maps = map_packages.iter().filter_map(|path| load_map_package(&data, path)).collect();
        Ok(ServerMod {
            data,
            rules,
            maps,
            infos: HashMap::default(),
            scanned: false,
        })
    }

    /// The text of a mod Fluent message without arguments, or the key if unknown.
    pub fn message(&self, key: &str) -> String {
        self.rules.message(key)
    }

    /// The text of a mod Fluent message with the arguments `args`, or the key if unknown.
    pub fn message_with(&self, key: &str, args: &[(&str, MessageArg)]) -> String {
        self.rules.message_with(key, args)
    }

    fn ensure_scanned(&mut self) {
        if !self.scanned {
            self.rescan_maps();
        }
    }

    /// The uids of the maps offered in the lobby, the map pool of a server without a map repository.
    pub fn lobby_maps(&mut self) -> Vec<String> {
        self.ensure_scanned();
        self.maps
            .iter()
            .filter(|(_, e)| e.visibility.as_deref().is_none_or(|v| v.split(',').any(|s| s.trim() == "Lobby")))
            .map(|(uid, _)| uid.clone())
            .collect()
    }

    /// The uid of a map given by uid or file name.
    pub fn resolve_map(&mut self, name: &str) -> Option<String> {
        if self.maps.contains_key(name) {
            return Some(name.to_string());
        }
        self.ensure_scanned();
        if self.maps.contains_key(name) {
            return Some(name.to_string());
        }
        self.maps.iter().find(|(_, e)| e.file_name == name).map(|(uid, _)| uid.clone())
    }

    /// Adds the maps that were added to the map folders since the last scan.
    pub fn rescan_maps(&mut self) {
        for (uid, entry) in scan_maps(&self.data) {
            self.maps.entry(uid).or_insert(entry);
        }
        self.scanned = true;
    }

    /// The first map folder of the `User` class, where `MapPreview.Install` puts downloaded maps.
    pub fn user_map_folder(&self) -> Option<PathBuf> {
        let folders = &self.data.manifest.map_folders;
        let (name, _) = folders.iter().find(|(_, classification)| *classification == "User")?;
        let name = name.strip_prefix('~').unwrap_or(name);
        Some(PathBuf::from(self.data.file_system.platform().resolve_path(name)))
    }

    /// Adds the downloaded package `path` in a map folder if it holds the map `uid` of a compatible mod, and deletes
    /// the file otherwise.
    pub fn add_downloaded_map(&mut self, path: &Path, uid: &str) -> Result<(), String> {
        match self.check_downloaded_map(path, uid) {
            Ok(entry) => {
                self.maps.insert(uid.to_string(), entry);
                Ok(())
            }
            Err(e) => {
                let _ = std::fs::remove_file(path);
                Err(e)
            }
        }
    }

    fn check_downloaded_map(&self, path: &Path, uid: &str) -> Result<MapEntry, String> {
        let name = path.display();
        let (found, entry) =
            load_map_package(&self.data, &path.to_string_lossy()).ok_or_else(|| format!("{name} is no map package in a map folder"))?;
        if found != uid {
            return Err(format!("{name} holds the map {found} instead of {uid}"));
        }
        let (_, map) = entry.open(&self.data).ok_or_else(|| format!("cannot read {name}"))?;
        let requires = map.section("RequiresMod").map(|v| v.value_str().to_string());
        if let Some(m) = requires.filter(|m| !self.data.manifest.map_compatibility.contains(m)) {
            return Err(format!("{name} is a map of the mod {m}"));
        }
        Ok(entry)
    }

    /// The package file of the known map `uid`, `None` for an unknown map or a map folder.
    pub fn map_file(&self, uid: &str) -> Option<PathBuf> {
        let entry = self.maps.get(uid)?;
        let folder = map_folders(&self.data).into_iter().nth(entry.folder)?;
        let path = Path::new(folder.package.name()).join(&entry.entry);
        path.is_file().then_some(path)
    }

    /// rustora: the answer of the map repository to a map details query (`hash/<uid>,<uid>/yaml`) for the known maps
    /// among `uids`, made from the server's own packages, so that clients in its lobby need no map repository. It
    /// holds the fields that `MapPreview.UpdateRemoteSearch` reads. `None` when the server knows none of the maps.
    pub fn map_details(&self, uids: &[&str]) -> Option<String> {
        let mut nodes = Vec::new();
        for uid in uids {
            let Some((package, map)) = self.maps.get(*uid).and_then(|e| e.open(&self.data)) else {
                continue;
            };
            nodes.push(MiniYamlNode::new(
                uid.to_string(),
                MiniYaml::new(None, self.map_detail_nodes(&package, &map)),
            ));
        }
        (!nodes.is_empty()).then(|| nodes_to_string(&nodes))
    }

    fn map_detail_nodes(&self, package: &Arc<dyn Package>, map: &MapPackage) -> Vec<MiniYamlNode> {
        use base64::Engine;
        let get = |key: &str| map.section(key).map_or("", |v| v.value_str()).to_string();
        let base64 = |data: &[u8]| base64::engine::general_purpose::STANDARD.encode(data);
        let players = map.section_nodes("Players");
        let playable = players
            .iter()
            .filter(|p| {
                p.value
                    .nodes
                    .iter()
                    .any(|n| n.key == "Playable" && n.value.value_str().eq_ignore_ascii_case("true"))
            })
            .count();
        let spawn_points: Vec<&str> = map
            .section_nodes("Actors")
            .iter()
            .filter(|a| a.value.value_str() == "mpspawn")
            .filter_map(|a| a.value.nodes.iter().find(|n| n.key == "Location").map(|n| n.value.value_str()))
            .collect();
        let grid_type = self
            .data
            .manifest
            .section("MapGrid")
            .and_then(|g| g.nodes.iter().find(|n| n.key == "Type"))
            .map_or("Rectangular", |n| n.value.value_str());
        let mut fields = vec![
            ("title", get("Title")),
            ("author", get("Author")),
            ("players", playable.to_string()),
            ("game_mod", get("RequiresMod")),
            ("map_hash", map.uid.clone()),
            ("bounds", get("Bounds")),
            ("spawnpoints", spawn_points.join(", ")),
            ("tileset", get("Tileset")),
            ("downloading", "True".to_string()),
            ("mapformat", map.format.to_string()),
            ("map_grid_type", grid_type.to_string()),
            ("categories", get("Categories")),
            ("players_block", base64(nodes_to_string(players).as_bytes())),
        ];
        if let Some(png) = package.get("map.png") {
            fields.push(("minimap", base64(&png)));
        }
        fields
            .into_iter()
            .map(|(key, value)| MiniYamlNode::new(key.to_string(), MiniYaml::new(Some(value), Vec::new())))
            .collect()
    }

    /// Whether the map `uid` is known, after a rescan if it is not.
    pub fn map_exists(&mut self, uid: &str) -> bool {
        if !self.maps.contains_key(uid) {
            self.rescan_maps();
        }
        self.maps.contains_key(uid)
    }

    /// The rules of the map `uid`, loaded on first use, with the status of `MapStatusCache`: incompatible when the
    /// custom rules of the map fail to load.
    pub fn map_info(&mut self, uid: &str) -> Result<Rc<MapInfo>, String> {
        if let Some(i) = self.infos.get(uid) {
            return Ok(i.clone());
        }
        if !self.map_exists(uid) {
            return Err(format!("unknown map {uid}"));
        }
        let (package, map) = self.maps[uid]
            .open(&self.data)
            .ok_or_else(|| format!("cannot read the package of map {uid}"))?;
        let mut info = self.rules.map_info(&self.data, &package, &map)?;
        if let Some(e) = custom_rules_error(&self.data, &package, &map) {
            log::info!(target: "server", "Failed to load rules for `{}` with error: {e}", info.title);
            info.status = MAP_STATUS_INCOMPATIBLE;
        }
        let info = Rc::new(info);
        self.infos.insert(uid.to_string(), info.clone());
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Writes a copy of the map `allies-01` with `extra_rules` appended to its rules into the user map folder.
    fn broken_copy(engine: &Path, support: &Path, name: &str, extra_rules: &str) {
        let folder = support.join("maps/ra/release-20250330").join(name);
        std::fs::create_dir_all(&folder).unwrap();
        for entry in std::fs::read_dir(engine.join("mods/ra/maps/allies-01")).unwrap() {
            let path = entry.unwrap().path();
            std::fs::copy(&path, folder.join(path.file_name().unwrap())).unwrap();
        }
        let rules = std::fs::read_to_string(folder.join("rules.yaml")).unwrap();
        std::fs::write(folder.join("rules.yaml"), rules + extra_rules).unwrap();
    }

    #[test]
    fn maps_whose_rules_fail_are_incompatible_like_in_openra() {
        let engine = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        if !engine.join("mods/ra/mod.yaml").exists() {
            return;
        }
        let support = std::env::temp_dir().join(format!("rustora-broken-map-test-{}", std::process::id()));
        broken_copy(&engine, &support, "broken-actor", "\nE1:\n\tSelectable:\n\t\t-NoSuchField:\n");
        broken_copy(&engine, &support, "broken-world", "\nWorld:\n\t-NoSuchTrait:\n");
        let mut game_mod = ServerMod::load(&engine, support.to_str().unwrap(), "ra", &[]).unwrap();
        let mut info = |name: &str| {
            let uid = game_mod.resolve_map(name).unwrap();
            game_mod.map_info(&uid).unwrap()
        };

        let good = info("allies-01");
        assert_eq!(good.status & MAP_STATUS_INCOMPATIBLE, 0);
        assert!(good.mission.is_some());
        let broken_actor = info("broken-actor");
        assert_eq!(broken_actor.status, MAP_STATUS_INCOMPATIBLE);
        assert!(broken_actor.mission.is_some(), "the world actor comes from the map");
        let broken_world = info("broken-world");
        assert_eq!(broken_world.status, MAP_STATUS_INCOMPATIBLE);
        assert!(broken_world.mission.is_none(), "the world actor comes from the mod");
        assert!(!broken_world.options.is_empty());
        std::fs::remove_dir_all(&support).unwrap();
    }

    #[test]
    fn map_details_answer_like_the_map_repository() {
        use base64::Engine;
        let engine = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        if !engine.join("mods/ra/mod.yaml").exists() {
            return;
        }
        let support = std::env::temp_dir().join(format!("rustora-map-details-test-{}", std::process::id()));
        let mut game_mod = ServerMod::load(&engine, support.to_str().unwrap(), "ra", &[]).unwrap();
        let uid = game_mod.resolve_map("ascent.oramap").unwrap();
        let unknown = "0".repeat(40);
        assert_eq!(game_mod.map_details(&[&unknown]), None);
        assert!(game_mod.map_file(&uid).is_some());

        let text = game_mod.map_details(&[&uid, &unknown]).unwrap();
        let nodes = MiniYaml::from_str(&text, "details", true).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].key, uid);
        let get = |key: &str| {
            nodes[0]
                .value
                .nodes
                .iter()
                .find(|n| n.key == key)
                .map(|n| n.value.value_str().to_string())
        };
        assert_eq!(get("downloading").as_deref(), Some("True"));
        assert_eq!(get("game_mod").as_deref(), Some("ra"));
        assert!(!get("title").unwrap().is_empty());
        let players: usize = get("players").unwrap().parse().unwrap();
        let spawns = get("spawnpoints").unwrap().split(',').count();
        assert_eq!((players > 0, spawns), (true, players * 2));
        let block = base64::engine::general_purpose::STANDARD
            .decode(get("players_block").unwrap())
            .unwrap();
        assert!(String::from_utf8(block).unwrap().contains("PlayerReference@"));
        let _ = std::fs::remove_dir_all(&support);
    }
}
