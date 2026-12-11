// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The server process of the OpenRA compatible game server: the network parts around the Server object of
//! `rustora-server-core`, which are its TCP listeners, the WebTransport endpoint, NAT, the advertising in the master
//! server, the LAN and IRC, the profile lookups, the map downloads, the asset proxy and the relay.

pub mod asset_proxy;
pub mod host;
pub mod map_files;
pub mod master_server;
pub mod nat;
pub mod relay;
