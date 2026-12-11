// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! OpenRA compatible game server (`OpenRA.Game/Server`).

pub mod asset_proxy;
pub mod auth;
pub mod connection;
pub mod datagrams;
pub mod dummy;
pub mod forensics;
mod initial_lobby;
pub mod lobby;
pub mod map_files;
pub mod master_server;
pub mod mod_info;
pub mod nat;
pub mod order_buffer;
pub mod relay;
pub mod server;
pub mod vote_kick;
