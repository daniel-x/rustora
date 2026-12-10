// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora: the script context of a build without Lua, for the browser, which has no C Lua. A map script fails at
//! once with a fatal error, which ends the game and shows the script error panel like a broken script.

use std::cell::RefCell;
use std::rc::Rc;

use rustora_engine::world::World;

const NO_LUA: &str = "This build runs no Lua map scripts.";

pub struct ScriptContext {
    pub error_message: RefCell<Option<String>>,
}

impl ScriptContext {
    pub fn new(world: &Rc<World>, _scripts: &[String]) -> Rc<ScriptContext> {
        log::error!(target: "lua", "{NO_LUA}");
        world.add_frame_end_task(Box::new(|w: &Rc<World>| w.end_game()));
        Rc::new(ScriptContext {
            error_message: RefCell::new(Some(NO_LUA.to_string())),
        })
    }

    pub fn fatal_error_occurred(&self) -> bool {
        true
    }

    pub fn world_loaded(&self) {}

    pub fn tick(&self) {}

    pub fn dispose(&self) {}
}
