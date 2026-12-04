// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Data that only the client uses: its settings, the map cache, the content installer, replays and the game
//! information they carry. The server never reads them.

pub mod cab;
pub mod crypto_util;
pub mod game_information;
pub mod installer;
pub mod irc_games;
pub mod lag_monitor;
pub mod local_profile;
pub mod map_cache;
pub mod player_profile;
pub mod replay;
pub mod settings;
pub mod skirmish_file;
