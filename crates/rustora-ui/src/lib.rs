// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! User interface of the rustora client: ports of `OpenRA.Game/Widgets`, `ChromeProvider`, `SpriteFont`,
//! `FluentProvider` and the widgets and logic classes of `OpenRA.Mods.Common/Widgets`.

pub mod annotations;
pub mod assets;
pub mod button_orders;
pub mod chrome;
pub mod command_orders;
pub mod cursor;
pub mod draw;
pub use rustora_game::fluent;
pub mod font;
pub mod geoip;
pub mod hotkeys;
pub mod input;
pub mod links;
pub mod load_screen;
pub mod loader;
pub mod logic;
pub mod map_repository;
pub mod minefield;
pub mod music;
pub mod net;
pub mod orders;
pub mod perf;
pub mod perf_stats;
pub mod place_building;
pub mod player_database;
pub mod screen_map;
pub mod screenshot;
pub mod viewport;
pub mod widget;
pub mod widgets;
pub mod world_sprites;
