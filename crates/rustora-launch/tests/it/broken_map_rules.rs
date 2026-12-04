// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! A map whose custom rules fail to merge plays with the rules of the mod, like `Map.PostInit` falls back to
//! `Ruleset.LoadDefaultsForTileSet` in OpenRA.

use std::path::PathBuf;
use std::sync::Arc;

use rustora_engine::world::WorldType;
use rustora_fs::Folder;
use rustora_game::map::MapPackage;
use rustora_launch::skirmish::{SkirmishDriver, skirmish_session};
use rustora_launch::{Step, load_world_of_type, open_map};

#[test]
fn a_map_with_broken_rules_plays_with_the_mod_rules() {
    let home = std::env::var_os("RUSTORA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."));
    let engine = home.join("openra-ref");
    if !engine.join("mods/ra/mod.yaml").exists() {
        return;
    }
    let support = home.join("testdata/support");
    let source = open_map(&engine, "ra", "ardennes.oramap").expect("ardennes");
    let folder = home.join("tmp").join(format!("broken-rules-map-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    for name in source.contents() {
        let mut data = source.get(&name).expect("map file");
        if name == "map.yaml" {
            data.extend_from_slice(b"\nRules:\n\tTESTDUMMY:\n\t\tInherits: E1\n\tE1:\n\t\tSelectable:\n\t\t\t-NoSuchField:\n");
        }
        std::fs::write(folder.join(&name), data).unwrap();
    }
    let package: Arc<dyn rustora_fs::Package> = Arc::new(Folder::new(&folder));
    let map = MapPackage::load(package.clone()).expect("the map loads");
    let lobby = skirmish_session(&map, &[], 0).expect("lobby");
    let (world, _, _) = load_world_of_type(
        &engine,
        support.to_str().expect("support dir"),
        package,
        lobby,
        false,
        WorldType::Regular,
    );
    assert!(world.rules().actor("e1").is_some());
    assert!(world.rules().actor("testdummy").is_none(), "the custom rules are dropped");
    let mut driver = SkirmishDriver::new(&world);
    for _ in 0..100 {
        assert_ne!(driver.step(), Step::Ended);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
