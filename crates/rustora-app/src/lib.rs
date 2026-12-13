// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The rustora client application, shared by the desktop binary and the browser build: the window with its event
//! loop, the game loop, and the client with its scene, network and user interface.

pub mod app;
mod bench;
pub mod client;
mod frames;
mod game_loop;
mod net;
mod palettes;
pub mod scene;
mod script_host;
mod single_player;
mod snapshot;
mod sprites;
mod ui_sprites;
pub mod window;

#[cfg(target_arch = "wasm32")]
pub use game_loop::set_page_clipboard;
#[cfg(target_arch = "wasm32")]
pub use rustora_ui::widget::Clipboard;
