// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Loads the RA mod, the map and the rules of a replay or a skirmish into a [`World`], and steps the game tick by tick.

pub mod net_client;
pub mod skirmish;

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use rustora_client::replay::Replay;
use rustora_engine::map::{Map, MapGrid};
use rustora_engine::order_manager::{OrderManager, ReplayConnection};
use rustora_engine::rules::{Ruleset, TraitRegistry};
use rustora_engine::sequence::ReadFile;
use rustora_engine::sound::AudioRules;
use rustora_engine::terrain::TerrainInfo;
use rustora_engine::weapon::WeaponRegistry;
use rustora_engine::world::{World, WorldType};
use rustora_fs::{Folder, MapFs, Package, Platform, ReadFs, ZipPackage};
use rustora_game::map::MapPackage;
use rustora_game::moddata::ModData;

/// Opens the map with the given uid from the `maps` folder of the mod `mod_id` or from the user map folders
/// `<support>/maps/<mod_id>/<version>`, like the `MapFolders` of the mod manifests.
pub fn find_map(engine: &Path, support: &str, mod_id: &str, uid: &str) -> Option<Arc<dyn Package>> {
    let mut folders = vec![engine.join("mods").join(mod_id).join("maps")];
    if let Ok(versions) = std::fs::read_dir(Path::new(support).join("maps").join(mod_id)) {
        let mut versions: Vec<_> = versions.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        versions.sort();
        folders.extend(versions);
    }
    folders.iter().find_map(|f| find_map_in(f, uid))
}

fn find_map_in(folder: &Path, uid: &str) -> Option<Arc<dyn Package>> {
    for e in std::fs::read_dir(folder).ok()?.flatten() {
        let p = e.path();
        let pkg: Arc<dyn Package> = if p.is_dir() {
            Arc::new(Folder::new(&p))
        } else {
            match ZipPackage::open_file(&p) {
                Some(z) => Arc::new(z),
                None => continue,
            }
        };
        if rustora_game::map::compute_uid(pkg.as_ref(), 12).ok() == Some(uid.to_string())
            || MapPackage::load(pkg.clone()).ok().is_some_and(|m| m.uid == uid)
        {
            return Some(pkg);
        }
    }
    None
}

/// The mod of a map: its `RequiresMod`, or `ra` for a map without one.
pub fn map_mod_id(map: &MapPackage) -> String {
    map.yaml
        .nodes
        .iter()
        .find(|n| n.key == "RequiresMod")
        .map(|n| n.value.value_str().trim().to_string())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "ra".to_string())
}

/// The mod of a replay: the `Mod` of its metadata, or `ra` for a replay without metadata.
pub fn replay_mod_id(replay: &Replay) -> String {
    replay
        .metadata
        .as_deref()
        .and_then(|m| rustora_client::game_information::GameInformation::deserialize(m, "replay").ok())
        .and_then(|info| info.root.mod_id)
        .unwrap_or_else(|| "ra".to_string())
}

fn load_terrain(md: &ModData, tileset: &str) -> TerrainInfo {
    for f in &md.manifest.tile_sets {
        let y = ModData::load_yaml(&md.file_system, std::slice::from_ref(f), None).expect("tileset");
        let info = TerrainInfo::load(&y).expect("terrain");
        if info.id == tileset {
            return info;
        }
    }
    panic!("unknown tileset {tileset}");
}

/// A loaded replay: the world after `load_complete`, the remaining replay data, and file access for assets.
pub struct LoadedGame {
    pub world: Rc<World>,
    pub replay: Replay,
    pub mod_data: Rc<ModData>,
    /// Opens a file from the map package or the mod file system.
    pub read_file: ReadFile,
}

pub fn load_game(engine: &Path, support: &str, replay_path: &str) -> LoadedGame {
    let mut replay = Replay::parse(&std::fs::read(replay_path).expect("read replay")).expect("parse replay");
    let lobby = replay.lobby_info.take().expect("lobby info");
    let uid = lobby.global_settings.map.clone().expect("map uid");
    let pkg = find_map(engine, support, &replay_mod_id(&replay), &uid).expect("map not found");
    let (world, mod_data, read_file) = load_world(engine, support, pkg, lobby, true);
    LoadedGame {
        world,
        replay,
        mod_data,
        read_file,
    }
}

/// Opens a map of the mod `mod_id` by its file or folder name, like `Launch.Map=ore-lord.oramap`.
pub fn open_map(engine: &Path, mod_id: &str, name: &str) -> Option<Arc<dyn Package>> {
    let p = engine.join("mods").join(mod_id).join("maps").join(name);
    if p.is_dir() {
        Some(Arc::new(Folder::new(&p)))
    } else {
        Some(Arc::new(ZipPackage::open_file(&p)?))
    }
}

/// Loads the mod of the map and the map `pkg` with its custom rules and creates a regular world for `lobby`.
pub fn load_world(
    engine: &Path,
    support: &str,
    pkg: Arc<dyn Package>,
    lobby: rustora_net::session::Session,
    is_replay: bool,
) -> (Rc<World>, Rc<ModData>, ReadFile) {
    load_world_of_type(engine, support, pkg, lobby, is_replay, WorldType::Regular)
}

/// The maps of the folder of the mod `mod_id` with the `Shellmap` visibility, by file or folder name.
pub fn shellmaps(engine: &Path, mod_id: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(engine.join("mods").join(mod_id).join("maps"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            open_map(engine, mod_id, name)
                .and_then(|pkg| MapPackage::load(pkg).ok())
                .is_some_and(|map| {
                    map.yaml
                        .nodes
                        .iter()
                        .find(|n| n.key == "Visibility")
                        .is_some_and(|n| n.value.value_str().split(',').any(|v| v.trim() == "Shellmap"))
                })
        })
        .collect();
    names.sort();
    names
}

/// Loads the mod of the map and the map `pkg` with its custom rules and creates the world for `lobby`.
pub fn load_world_of_type(
    engine: &Path,
    support: &str,
    pkg: Arc<dyn Package>,
    lobby: rustora_net::session::Session,
    is_replay: bool,
    world_type: WorldType,
) -> (Rc<World>, Rc<ModData>, ReadFile) {
    load_world_with_sound(engine, support, pkg, lobby, is_replay, world_type, false, &mut || {})
}

/// [`load_world_of_type`] with the choice to queue the sound calls of the world for a client, from its creation on.
/// `progress` runs between the loading steps, where OpenRA calls `LoadScreen.Display`.
#[allow(clippy::too_many_arguments)]
pub fn load_world_with_sound(
    engine: &Path,
    support: &str,
    pkg: Arc<dyn Package>,
    lobby: rustora_net::session::Session,
    is_replay: bool,
    world_type: WorldType,
    sound: bool,
    progress: &mut dyn FnMut(),
) -> (Rc<World>, Rc<ModData>, ReadFile) {
    build_world(engine, support, pkg, lobby, is_replay, world_type, sound, false, progress)
}

/// Creates the world of the save game `save` and restores its state, see `rustora_engine::savegame`.
pub fn restore_game(
    engine: &Path,
    support: &str,
    save: &[u8],
    is_replay: bool,
    sound: bool,
) -> Result<(Rc<World>, Rc<ModData>, ReadFile), String> {
    let (header, _) = rustora_engine::savegame::SaveHeader::read(save)?;
    let pkg = find_map(engine, support, &header.mod_id, &header.map_uid).ok_or_else(|| format!("map {} not found", header.map_uid))?;
    restore_game_from(engine, support, pkg, save, is_replay, sound)
}

/// [`restore_game`] with the map package `pkg` of the save game.
pub fn restore_game_from(
    engine: &Path,
    support: &str,
    pkg: Arc<dyn Package>,
    save: &[u8],
    is_replay: bool,
    sound: bool,
) -> Result<(Rc<World>, Rc<ModData>, ReadFile), String> {
    let (header, _) = rustora_engine::savegame::SaveHeader::read(save)?;
    let lobby = rustora_net::session::Session::deserialize(&header.lobby, "save game").map_err(|e| e.to_string())?;
    let (world, md, read_file) = build_world(engine, support, pkg, lobby, is_replay, WorldType::Regular, sound, true, &mut || {});
    rustora_engine::savegame::restore(&world, save)?;
    Ok((world, md, read_file))
}

/// Writes the save game of `world`.
pub fn save_game(world: &Rc<World>) -> Result<Vec<u8>, String> {
    rustora_engine::savegame::save(world, &map_mod_id(&world.map().package))
}

#[allow(clippy::too_many_arguments)]
fn build_world(
    engine: &Path,
    support: &str,
    pkg: Arc<dyn Package>,
    lobby: rustora_net::session::Session,
    is_replay: bool,
    world_type: WorldType,
    sound: bool,
    restoring: bool,
    progress: &mut dyn FnMut(),
) -> (Rc<World>, Rc<ModData>, ReadFile) {
    rustora_mods_common::register_persist();
    let map_package = MapPackage::load(pkg.clone()).expect("load map");
    let md = ModData::load(Platform::new(engine, support), &map_mod_id(&map_package)).expect("load mod");
    progress();

    let fs = MapFs {
        package: pkg.as_ref(),
        fs: &md.file_system,
    };
    let mut registry = TraitRegistry::default();
    rustora_mods_common::register(&mut registry);
    rustora_scripting::register(&mut registry);
    let mut weapon_registry = WeaponRegistry::default();
    rustora_mods_common::weapons::register_weapon_parts(&mut weapon_registry);
    progress();
    let rules = load_ruleset(&fs, &md, Some(&map_package), &registry, &weapon_registry).unwrap_or_else(|e| {
        let title = map_package.section("Title").map_or("", |t| t.value_str());
        log::info!(target: "debug", "Failed to load rules for {title} with error");
        log::info!(target: "debug", "{e}");
        load_ruleset(&md.file_system, &md, None, &registry, &weapon_registry).expect("default rules")
    });
    let rules = Rc::new(rules);
    progress();
    let map_package_sequences = map_package.section("Sequences").cloned();
    let tileset = map_package
        .yaml
        .nodes
        .iter()
        .find(|n| n.key == "Tileset")
        .map(|n| n.value.value_str().to_string())
        .expect("tileset");
    let terrain = Rc::new(load_terrain(&md, &tileset));
    let map = Rc::new(Map::load(map_package, MapGrid::default(), terrain).expect("map"));

    let sequences = ModData::load_yaml(&fs, &md.manifest.sequences, map_package_sequences.as_ref()).expect("sequences");
    let md = Rc::new(md);
    let md2 = md.clone();
    let read_file: ReadFile = Rc::new(move |name: &str| pkg.get(name).or_else(|| md2.file_system.try_open(name)));
    map.set_read_file(read_file.clone());
    map.set_sequences(Rc::new(rustora_engine::sequence::SequenceSet::new(
        &sequences,
        &tileset,
        read_file.clone(),
    )));
    let (timestep, order_latency) = game_speed(&md, &lobby);
    let world = World::new(map, rules, lobby, world_type, timestep, order_latency);
    world.set_is_replay(is_replay);
    world.sound.set_enabled(sound);
    world.set_restoring(restoring);
    progress();
    world.load_complete();
    progress();
    (world, md, read_file)
}

/// Port of `Ruleset.Load` with the custom rules of `map`, read from `fs`. Without a map it loads the rules of the mod,
/// which `Map.PostInit` falls back to with `Ruleset.LoadDefaultsForTileSet` when the custom rules fail.
fn load_ruleset(
    fs: &dyn ReadFs,
    md: &ModData,
    map: Option<&MapPackage>,
    registry: &TraitRegistry,
    weapon_registry: &WeaponRegistry,
) -> Result<Ruleset, String> {
    let load =
        |files: &[String], section: &str| ModData::load_yaml(fs, files, map.and_then(|m| m.section(section))).map_err(|e| e.to_string());
    let m = &md.manifest;
    let audio = AudioRules::load(
        &load(&m.voices, "Voices")?,
        &load(&m.notifications, "Notifications")?,
        &load(&m.music, "Music")?,
    );
    let ruleset = Ruleset::load(registry, weapon_registry, &load(&m.rules, "Rules")?, &load(&m.weapons, "Weapons")?)?;
    Ok(ruleset.with_audio(Rc::new(audio)))
}

/// Outcome of one [`ReplayDriver::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Ticked,
    Waiting,
    Ended,
}

/// Feeds the orders of a replay into the world one net frame at a time.
pub struct ReplayDriver {
    pub orders: OrderManager,
    world: Rc<World>,
    idle: u32,
}

impl ReplayDriver {
    pub fn new(world: &Rc<World>, replay: Replay) -> ReplayDriver {
        let mut orders = OrderManager::new(world.clone(), Box::new(ReplayConnection::new(replay.chunks, world.order_latency)));
        orders.start_on_order = true;
        ReplayDriver {
            orders,
            world: world.clone(),
            idle: 0,
        }
    }

    /// The driver of a replay whose world was restored from a save game: it continues with the orders of the
    /// frames after the save.
    pub fn resumed(world: &Rc<World>, replay: Replay) -> ReplayDriver {
        let net_frame = world.net_frame_number();
        let (connection, disconnected) = ReplayConnection::resumed(replay.chunks, world.order_latency, net_frame);
        let mut orders = OrderManager::new(world.clone(), Box::new(connection));
        orders.resume(net_frame, world.local_frame_number(), &disconnected);
        ReplayDriver {
            orders,
            world: world.clone(),
            idle: 0,
        }
    }

    /// Advances the world by one tick if the orders for it are available.
    pub fn step(&mut self) -> Step {
        if self.idle > 10 {
            return Step::Ended;
        }
        self.orders.tick_immediate();
        if self.orders.try_tick() {
            self.idle = 0;
            self.world.tick();
            Step::Ticked
        } else {
            self.idle += 1;
            if self.idle > 10 { Step::Ended } else { Step::Waiting }
        }
    }
}

fn format_actors(actors: &Option<Vec<Option<rustora_engine::actor::ActorRef>>>) -> String {
    match actors {
        None => "-".into(),
        Some(v) => v
            .iter()
            .map(|a| a.as_ref().map_or_else(|| "null".to_string(), |a| a.id.to_string()))
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// `RustoraHarness.FormatOrder`: one line of a bot order dump.
pub fn format_order(tick: i32, o: &rustora_engine::order::Order) -> String {
    use rustora_engine::target::TargetType;
    let t = &o.target;
    let target = match t.target_type() {
        TargetType::Actor => format!("actor:{}", t.actor().expect("actor target").id),
        TargetType::FrozenActor => format!("frozen:{}", t.frozen_actor().expect("frozen target").id()),
        TargetType::Terrain => {
            let p = t.center_position();
            format!("terrain:{},{},{}", p.x, p.y, p.z)
        }
        TargetType::Invalid => "none".into(),
    };
    let cap = |b: bool| if b { "True" } else { "False" };
    format!(
        "{tick} {} {} {target} {} {},{} {} {} {} {} {}",
        o.order_string,
        o.subject.as_ref().map_or_else(|| "-".to_string(), |a| a.id.to_string()),
        o.target_string.as_deref().unwrap_or("-"),
        o.extra_location.x(),
        o.extra_location.y(),
        format_actors(&o.extra_actors),
        o.extra_data,
        cap(o.queued),
        cap(o.is_immediate),
        format_actors(&o.grouped_actors),
    )
}

/// The `Timestep` and `OrderLatency` of the lobby's `gamespeed` option, read from the mod's `GameSpeeds`, as in the
/// `World` constructor.
fn game_speed(md: &ModData, lobby: &rustora_net::session::Session) -> (i32, i32) {
    let Some(speeds) = md.manifest.yaml.get("GameSpeeds") else {
        return (40, 3);
    };
    let default = speeds
        .node_with_key("DefaultSpeed")
        .map(|n| n.value.value_str().to_string())
        .unwrap_or_default();
    let name = lobby.global_settings.option_str("gamespeed", &default);
    let speed = speeds
        .node_with_key("Speeds")
        .ok()
        .and_then(|s| s.value.nodes.iter().find(|n| n.key == name));
    let int = |k: &str, fallback: i32| {
        speed
            .and_then(|n| n.value.nodes.iter().find(|c| c.key == k))
            .and_then(|c| c.value.value_str().trim().parse().ok())
            .unwrap_or(fallback)
    };
    (int("Timestep", 40), int("OrderLatency", 3))
}
