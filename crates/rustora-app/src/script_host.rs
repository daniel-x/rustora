// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The client side of the script globals that reach outside the simulation: map messages, text lines,
//! the camera and the mission text. Without the Lua feature no script fills it, and the parts for the scripts stay
//! unused.
#![cfg_attr(not(feature = "lua"), allow(dead_code))]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rustora_core::fieldloader::Color;
use rustora_core::world_types::WPos;
use rustora_engine::map::Map;
use rustora_engine::player::PlayerRef;
#[cfg(feature = "lua")]
use rustora_engine::world::World;
#[cfg(feature = "lua")]
use rustora_scripting::host::{MessageArg, ScriptHost};
use rustora_ui::assets::Assets;
#[cfg(feature = "lua")]
use rustora_ui::fluent::MessageArg as UiArg;
use rustora_ui::fluent::Messages;
use rustora_ui::net::TextNotificationPool;

const WHITE: Color = Color::from_argb(255, 255, 255, 255);

/// A text line a script added with `Media.DisplayMessage`, `DisplaySystemMessage` or `Debug`.
pub struct ScriptLine {
    pub pool: TextNotificationPool,
    pub prefix: String,
    pub text: String,
    pub prefix_color: Option<Color>,
}

/// A video a script asked to play, with what runs when it ends.
pub struct MovieRequest {
    pub movie: String,
    pub fullscreen: bool,
    pub on_complete: Box<dyn FnOnce()>,
}

/// A `Media.PlayMusic`, `SetBackgroundMusic` or `StopMusic` call, carried out on the `MusicPlaylist` after the
/// world tick, since the playlist of the client only exists once the world has loaded.
pub enum MusicRequest {
    Play(Option<String>, Box<dyn FnOnce()>),
    Background(Option<String>),
    Stop,
}

/// The center of a new `Viewport`, which `WorldLoaded` sees as `Camera.Position`: the middle of the map bounds in
/// world pixels.
fn initial_camera_center(map: &Map) -> WPos {
    let (left, top) = crate::scene::world_to_px(map.projected_top_left());
    let (right, bottom) = crate::scene::world_to_px(map.projected_bottom_right());
    let (l, t) = (left as i32, top as i32);
    let (x, y) = (l + (right as i32 - l) / 2, t + (bottom as i32 - t) / 2);
    let tile = crate::scene::TILE_SIZE as i32;
    WPos::new(x * 1024 / tile, y * 1024 / tile, 0)
}

/// `Map.Open` as a file system, for the `FluentMessages` of a map.
struct MapFs<'a>(&'a Map);

impl rustora_fs::ReadFs for MapFs<'_> {
    fn try_open(&self, filename: &str) -> Option<Vec<u8>> {
        self.0.open(filename)
    }

    fn exists(&self, filename: &str) -> bool {
        self.0.open(filename).is_some()
    }
}

/// The [`ScriptHost`] of the client. The client feeds it the camera position and the local player and drains
/// what the scripts asked for after each world tick.
pub struct ClientScriptHost {
    assets: Rc<RefCell<Assets>>,
    map_messages: RefCell<Option<Messages>>,
    pub local_player: RefCell<Option<PlayerRef>>,
    pub camera: Cell<Option<WPos>>,
    pub camera_request: Cell<Option<WPos>>,
    pub lines: RefCell<Vec<ScriptLine>>,
    pub mission_text: RefCell<(String, Color)>,
    pub movies: RefCell<Vec<MovieRequest>>,
    pub music: RefCell<Vec<MusicRequest>>,
}

impl ClientScriptHost {
    pub fn new(assets: Rc<RefCell<Assets>>) -> ClientScriptHost {
        ClientScriptHost {
            assets,
            map_messages: RefCell::new(None),
            local_player: RefCell::new(None),
            camera: Cell::new(None),
            camera_request: Cell::new(None),
            lines: RefCell::new(Vec::new()),
            mission_text: RefCell::new((String::new(), WHITE)),
            movies: RefCell::new(Vec::new()),
            music: RefCell::new(Vec::new()),
        }
    }
}

#[cfg(feature = "lua")]
impl ScriptHost for ClientScriptHost {
    /// Loads the `FluentMessages` of the map, the map bundle of `FluentProvider`, and resets the state of the
    /// previous world.
    fn script_context_created(&self, world: &Rc<World>) {
        let map = world.map();
        let files: Vec<String> = map
            .package
            .yaml
            .node_with_key_or_default("FluentMessages")
            .ok()
            .flatten()
            .map(|n| {
                n.value
                    .value_str()
                    .split(',')
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        *self.map_messages.borrow_mut() = (!files.is_empty()).then(|| Messages::new(&files, &MapFs(map)));
        self.camera.set(Some(initial_camera_center(map)));
        self.lines.borrow_mut().clear();
        self.movies.borrow_mut().clear();
        self.music.borrow_mut().clear();
        self.camera_request.set(None);
        *self.mission_text.borrow_mut() = (String::new(), WHITE);
    }

    /// `FluentProvider.GetMessage`: the mod messages take precedence over the map messages.
    fn fluent_message(&self, key: &str, args: &[(String, MessageArg)]) -> String {
        let args: Vec<(&str, UiArg)> = args
            .iter()
            .map(|(name, value)| {
                let value = match value {
                    MessageArg::Text(t) => UiArg::Text(t),
                    MessageArg::Number(n) => UiArg::Number(*n as i64),
                };
                (name.as_str(), value)
            })
            .collect();
        if let Some(message) = self.assets.borrow().messages.try_get(key, &args) {
            return message;
        }
        match self.map_messages.borrow().as_ref() {
            Some(map) => map.get_with(key, &args),
            None => key.to_string(),
        }
    }

    fn render_or_local_player(&self, _world: &World) -> Option<PlayerRef> {
        self.local_player.borrow().clone()
    }

    fn add_text_line(&self, kind: &str, prefix: &str, text: &str, color: Option<Color>) {
        let (pool, prefix) = match kind {
            "Mission" => (TextNotificationPool::Mission, prefix),
            "Debug" => (TextNotificationPool::System, "Debug"),
            "Chat" => (TextNotificationPool::Chat, prefix),
            _ => (TextNotificationPool::System, prefix),
        };
        self.lines.borrow_mut().push(ScriptLine {
            pool,
            prefix: prefix.to_string(),
            text: text.to_string(),
            prefix_color: color,
        });
    }

    fn camera_position(&self) -> Option<WPos> {
        self.camera.get()
    }

    fn set_camera_position(&self, pos: WPos) {
        self.camera.set(Some(pos));
        self.camera_request.set(Some(pos));
    }

    /// A missing video completes at once, inside the script call, as the `FileNotFoundException` path of
    /// `Media.PlayFMVFullscreen`; an existing one plays after the world tick.
    fn play_movie(&self, movie: &str, fullscreen: bool, on_complete: Box<dyn FnOnce()>) {
        if !self.assets.borrow().fs.exists(movie) {
            on_complete();
            return;
        }
        self.movies.borrow_mut().push(MovieRequest {
            movie: movie.to_string(),
            fullscreen,
            on_complete,
        });
    }

    fn play_music(&self, track: Option<&str>, on_complete: Box<dyn FnOnce()>) {
        self.music
            .borrow_mut()
            .push(MusicRequest::Play(track.map(String::from), on_complete));
    }

    fn music(&self, command: &str, track: Option<&str>) {
        let request = match command {
            "SetBackgroundMusic" => MusicRequest::Background(track.map(String::from)),
            _ => MusicRequest::Stop,
        };
        self.music.borrow_mut().push(request);
    }

    fn set_mission_text(&self, text: &str, color: Option<Color>) {
        *self.mission_text.borrow_mut() = (text.to_string(), color.unwrap_or(WHITE));
    }
}
