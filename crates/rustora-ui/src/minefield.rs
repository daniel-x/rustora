// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! `Minelayer.MinefieldOrderGenerator` and the client part of `Minelayer.BeginMinefield`.

use std::cell::RefCell;
use std::rc::Rc;

use rustora_core::world_types::{CPos, WAngle, WVec};
use rustora_engine::actor::ActorRef;
use rustora_engine::order::Order;
use rustora_engine::render::{PaletteRef, Renderable, SpriteRenderable};
use rustora_engine::target::Target;
use rustora_engine::traits::subcell::FULL_CELL;
use rustora_mods_common::interfaces::IPositionable;
use rustora_mods_common::locomotor::BlockedByActor;
use rustora_mods_common::minelayer::{Minelayer, MinelayerInfo, get_minefield_cells};
use rustora_mods_common::mobile::Mobile;

use crate::input::{MouseButton, MouseEvent, MouseInput};
use crate::logic::ingame::Ingame;
use crate::orders::{OrderContext, OrderGenerator};

const TERRAIN_PALETTE: &str = "terrain";

/// `MinefieldOrderGenerator`: the second click of a minefield chooses its end.
pub struct MinefieldOrderGenerator {
    minelayers: RefCell<Vec<ActorRef>>,
    minefield_start: CPos,
    queued: bool,
    cursor: String,
}

impl MinefieldOrderGenerator {
    pub fn new(minelayer: &ActorRef, minefield_start: CPos, queued: bool) -> MinefieldOrderGenerator {
        let cursor = minelayer
            .info
            .trait_info::<MinelayerInfo>()
            .map_or_else(|| "ability".into(), |i| i.ability_cursor.clone());
        MinefieldOrderGenerator {
            minelayers: RefCell::new(vec![minelayer.clone()]),
            minefield_start,
            queued,
            cursor,
        }
    }

    fn cancel_button(ctx: &OrderContext) -> MouseButton {
        if ctx.use_classic_mouse_style {
            MouseButton::Right
        } else {
            MouseButton::Left
        }
    }
}

/// The `Minelayer.BeginMinefield` part of each `BeginMinefield` order: the first minelayer switches the client to a
/// `MinefieldOrderGenerator`, the others join it.
pub fn begin_minefields(ingame: &Ingame, orders: &[Order]) {
    for o in orders.iter().filter(|o| o.order_string == "BeginMinefield") {
        let Some(minelayer) = o.subject.as_ref() else {
            continue;
        };
        if !ingame.order_generator().add_minelayer(minelayer) {
            let start = ingame.world.map().cell_containing(o.target.center_position());
            ingame.set_order_generator(Rc::new(MinefieldOrderGenerator::new(minelayer, start, o.queued)));
        }
    }
}

impl OrderGenerator for MinefieldOrderGenerator {
    fn order(&self, ctx: &OrderContext, cell: CPos, _world_px: (i32, i32), mi: &MouseInput) -> Vec<Order> {
        let left_down = mi.button == MouseButton::Left && mi.event == MouseEvent::Down;
        let right_up = mi.button == MouseButton::Right && mi.event == MouseEvent::Up;
        if !left_down && !right_up {
            return Vec::new();
        }
        if mi.button == Self::cancel_button(ctx) {
            ctx.cancel_input_mode();
            return Vec::new();
        }
        if mi.button != ctx.action_button() {
            return Vec::new();
        }
        ctx.cancel_input_mode();
        self.minelayers
            .borrow()
            .iter()
            .map(|m| {
                let mut order = Order::new(
                    "PlaceMinefield",
                    Some(m.clone()),
                    Target::from_cell(ctx.world, cell, FULL_CELL),
                    self.queued,
                );
                order.extra_location = self.minefield_start;
                order
            })
            .collect()
    }

    fn get_cursor(&self, _ctx: &OrderContext, _cell: CPos, _world_px: (i32, i32), _mi: &MouseInput) -> Option<String> {
        Some(self.cursor.clone())
    }

    fn selection_changed(&self, ctx: &OrderContext) {
        let selected: Vec<ActorRef> = ctx
            .selection
            .actors()
            .into_iter()
            .filter(|a| !a.is_dead() && a.info.has_trait_info::<MinelayerInfo>())
            .collect();
        let empty = selected.is_empty();
        *self.minelayers.borrow_mut() = selected;
        if empty {
            ctx.cancel_input_mode();
        }
    }

    fn add_minelayer(&self, minelayer: &ActorRef) -> bool {
        self.minelayers.borrow_mut().push(minelayer.clone());
        true
    }

    /// `RenderAboveShroud`: the cells of the minefield up to the mouse, by whether a mine can go there.
    fn render_above_shroud(&self, ctx: &OrderContext, out: &mut Vec<Renderable>) {
        let minelayers = self.minelayers.borrow();
        let Some(minelayer) = minelayers.iter().find(|m| m.is_in_world() && !m.is_dead()) else {
            return;
        };
        let Some(trait_) = minelayer.trait_or_default::<Minelayer>() else {
            return;
        };
        let world = ctx.world;
        let map = world.map();
        let info = &trait_.info;
        let valid = MinelayerInfo::overlay_tile(world, &info.tile_valid_name);
        let unknown = MinelayerInfo::overlay_tile(world, &info.tile_unknown_name);
        let blocked = MinelayerInfo::overlay_tile(world, &info.tile_invalid_name);
        let mouse = crate::widgets::world_interaction::view_to_world(ctx.view.view_to_world_px(ctx.view.last_mouse));
        let depth = minelayers
            .iter()
            .filter_map(|m| m.info.trait_info::<MinelayerInfo>())
            .map(|i| i.minefield_depth)
            .max_by_key(|d| d.length)
            .unwrap_or(info.minefield_depth);
        let movement = minelayer.trait_::<dyn IPositionable>();
        let mobile = minelayer.trait_or_default::<Mobile>();
        let viewer = ctx.render_player.map(|p| p.shroud());
        for c in get_minefield_cells(self.minefield_start, mouse, depth) {
            let tile = if !map.contains(c) || viewer.as_ref().is_some_and(|s| !s.is_explored(c)) {
                &blocked
            } else if viewer.as_ref().is_some_and(|s| !s.is_visible(c)) {
                &unknown
            } else if !trait_.is_cell_acceptable(minelayer, c)
                || !movement.can_enter_cell(c, None, BlockedByActor::Immovable)
                || mobile.as_ref().is_some_and(|m| !m.can_stay_in_cell(c))
            {
                &blocked
            } else {
                &valid
            };
            out.push(Renderable::Sprite(SpriteRenderable {
                sequence: tile.clone(),
                frame: 0,
                facing: WAngle::default(),
                pos: map.center_of_cell(c),
                offset: WVec::ZERO,
                z_offset: -511,
                palette: PaletteRef::named(TERRAIN_PALETTE),
                alpha: 1.0,
                replace_color: None,
                is_decoration: true,
            }));
        }
    }
}
