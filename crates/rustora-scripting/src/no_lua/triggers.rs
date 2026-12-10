// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora: `ScriptTriggers` of a build without Lua: the rules load, but the actors get no trait, because no script
//! subscribes to their events.

use rustora_derive::FieldLoad;
use rustora_engine::info_impl;

#[derive(Clone, Debug, Default, FieldLoad)]
pub struct ScriptTriggersInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
}

info_impl!(ScriptTriggersInfo => |_info, _init| None);
