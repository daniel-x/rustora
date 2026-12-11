// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The Server object of the OpenRA compatible game server (`OpenRA.Game/Server`): the lobby, the orders and the game
//! of its clients, which connect over any byte stream. It opens no sockets and makes no web requests; the server
//! process `rustora-server` adds those, and the clients host it in their process for single player games.

pub mod auth;
pub mod connection;
pub mod datagrams;
pub mod dummy;
pub mod forensics;
mod initial_lobby;
pub mod lobby;
pub mod mod_info;
pub mod order_buffer;
pub mod server;
pub mod vote_kick;
