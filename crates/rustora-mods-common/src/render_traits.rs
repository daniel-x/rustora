// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Cosmetic render traits that add overlays, effects or animations to an actor (`Traits/Render/*`).

use rustora_engine::sequence::AfterAnim;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

use rustora_core::fieldloader::Color;
use rustora_core::hash::{IndexMap, IndexSet};
use rustora_core::world_types::{CPos, CVec, WAngle, WDist, WPos, WVec};
use rustora_derive::FieldLoad;
use rustora_engine::actor::ActorRef;
use rustora_engine::bitset::BitSet;
use rustora_engine::conditional::*;
use rustora_engine::damage::{AttackInfo, DamageState, DamageTypeTag};
use rustora_engine::effect::EffectRef;
use rustora_engine::render::{IRender, IRenderModifier, PaletteRef, Renderable, render_animation_with_offset};
use rustora_engine::rules::TraitRegistry;
use rustora_engine::sequence::{Animation, AnimationWithOffset};
use rustora_engine::target::Target;
use rustora_engine::traits::*;
use rustora_engine::{conditional_plumbing, conditional_simple, info_impl, load_info, register_traits};

use crate::attack::{Armament, Barrel};
use crate::building::BuildingInfo;
use crate::effects::{Contrail, SharedContrail, SpriteEffect};
use crate::interfaces::*;
use crate::render::{BodyOrientation, RenderSprites, WithSpriteBody};
use crate::resupply::{INotifyResupply, RESUPPLY_REARM, RESUPPLY_REPAIR};
use crate::support_powers::INotifySupportPower;

pub fn register(r: &mut TraitRegistry) {
    r.register("WithBuildingBib", |n| load_info!(WithBuildingBibInfo, n));
    r.register("WithDeathAnimation", |n| load_info!(WithDeathAnimationInfo, n));
    r.register("WithMuzzleOverlay", |n| load_info!(WithMuzzleOverlayInfo, n));
    r.register("LeavesTrails", |n| load_info!(LeavesTrailsInfo, n));
    r.register("Contrail", |n| load_info!(ContrailInfo, n));
    r.register("WithDamageOverlay", |n| load_info!(WithDamageOverlayInfo, n));
    r.register("WithColoredOverlay", |n| load_info!(WithColoredOverlayInfo, n));
    r.register("WithShadow", |n| load_info!(WithShadowInfo, n));
    r.register("WithResupplyAnimation", |n| load_info!(WithResupplyAnimationInfo, n));
    r.register("WithParachute", |n| load_info!(WithParachuteInfo, n));
    r.register("WithTurretAttackAnimation", |n| load_info!(WithTurretAttackAnimationInfo, n));
    r.register("WithTeslaChargeAnimation", |n| load_info!(WithTeslaChargeAnimationInfo, n));
    r.register("WithSupportPowerActivationAnimation", |n| {
        load_info!(WithSupportPowerActivationAnimationInfo, n)
    });
    r.register("WithLandingCraftAnimation", |n| load_info!(WithLandingCraftAnimationInfo, n));
    r.register("WithCrateBody", |n| load_info!(WithCrateBodyInfo, n));
    r.register("WithIdleAnimation", |n| load_info!(WithIdleAnimationInfo, n));
    r.register("WithMoveAnimation", |n| load_info!(WithMoveAnimationInfo, n));
    r.register("WithAttackAnimation", |n| load_info!(WithAttackAnimationInfo, n));
    r.register("WithAttackOverlay", |n| load_info!(WithAttackOverlayInfo, n));
    r.register("WithSupportPowerActivationOverlay", |n| {
        load_info!(WithSupportPowerActivationOverlayInfo, n)
    });
    r.register("WithDeliveryAnimation", |n| load_info!(WithDeliveryAnimationInfo, n));
    r.register("WithResourceLevelOverlay", |n| load_info!(WithResourceLevelOverlayInfo, n));
}

fn body_named(self_: &ActorRef, name: &str) -> Rc<WithSpriteBody> {
    self_
        .traits_implementing::<WithSpriteBody>()
        .into_iter()
        .find(|w| w.info.name == name)
        .unwrap_or_else(|| panic!("{} has no sprite body {name}", self_.info.name))
}

fn normalized_color(c: Color) -> ([f32; 3], f32) {
    (
        [c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0],
        c.a() as f32 / 255.0,
    )
}

/// `RenderUtils.ZOffsetFromCenter`.
fn z_offset_from_center(self_: &ActorRef, pos: WPos, offset: i32) -> i32 {
    let d = self_.center_position() - pos;
    d.y + d.z + offset
}

/// `Traits/Render/WithBuildingBib.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithBuildingBibInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    pub sequence: String,
    pub palette: String,
    pub has_minibib: bool,
}

impl Default for WithBuildingBibInfo {
    fn default() -> Self {
        WithBuildingBibInfo {
            instance_name: None,
            sequence: "bib".into(),
            palette: "terrain".into(),
            has_minibib: false,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithBuildingBib {
    info: Rc<WithBuildingBibInfo>,
    #[persist(in_place)]
    anims: RefCell<Vec<Rc<Animation>>>,
}

register_traits!(WithBuildingBib: INotifyAddedToWorld, INotifyRemovedFromWorld);
info_impl!(WithBuildingBibInfo => |info, _init| Some(Rc::new(WithBuildingBib { info, anims: RefCell::new(Vec::new()) })));

impl INotifyAddedToWorld for WithBuildingBib {
    fn added_to_world(&self, self_: &ActorRef) {
        let rs = self_.trait_::<RenderSprites>();
        let bi = self_.info.trait_info::<BuildingInfo>().expect("WithBuildingBib requires Building");
        let w = self_.world();
        let map = w.map();
        let rows = if self.info.has_minibib { 1 } else { 2 };
        let width = bi.dimensions.x;
        let bib_offset = bi.dimensions.y - rows;
        let center_offset = bi.center_offset(&w);
        let location = self_.location();
        for i in 0..rows * width {
            let anim = Animation::new(map.sequences().clone(), &rs.get_image(self_), None, None);
            let cell = location + CVec::new(i % width, i / width + bib_offset);
            let test = format!("{}-{}", self.info.sequence, map.terrain_type_info(cell).ty);
            let sequence = if anim.has_sequence(&test) {
                test.as_str()
            } else {
                self.info.sequence.as_str()
            };
            anim.play_fetch_index_saved(sequence, Rc::new(crate::render::FrameIndex::Constant(i)));
            anim.is_decoration.set(true);
            let offset = map.center_of_cell(cell) - map.center_of_cell(location) - center_offset;
            let z = -(offset.y + center_offset.y + 512);
            rs.add(
                AnimationWithOffset {
                    animation: anim.clone(),
                    offset_func: Some(Rc::new(move || offset)),
                    disable_func: None,
                    zoffset_func: Some(Rc::new(move |_| z)),
                },
                Some(self.info.palette.clone()),
                false,
            );
            self.anims.borrow_mut().push(anim);
        }
    }
}

impl INotifyRemovedFromWorld for WithBuildingBib {
    fn removed_from_world(&self, self_: &ActorRef) {
        let rs = self_.trait_::<RenderSprites>();
        for a in self.anims.borrow_mut().drain(..) {
            rs.remove(&a);
        }
    }
}

/// `Traits/Render/WithDeathAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithDeathAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub death_sequence: String,
    pub death_sequence_palette: String,
    pub death_palette_is_player_palette: bool,
    pub use_death_type_suffix: bool,
    pub crushed_sequence: Option<String>,
    pub crushed_sequence_palette: String,
    pub crushed_palette_is_player_palette: bool,
    pub death_types: IndexMap<String, Vec<String>>,
    pub fallback_sequence: Option<String>,
    pub delay: i32,
}

impl Default for WithDeathAnimationInfo {
    fn default() -> Self {
        WithDeathAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            death_sequence: "die".into(),
            death_sequence_palette: "player".into(),
            death_palette_is_player_palette: true,
            use_death_type_suffix: true,
            crushed_sequence: None,
            crushed_sequence_palette: "effect".into(),
            crushed_palette_is_player_palette: false,
            death_types: IndexMap::default(),
            fallback_sequence: None,
            delay: 0,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithDeathAnimation {
    info: Rc<WithDeathAnimationInfo>,
    state: ConditionalState,
    crushed: Cell<bool>,
}

register_traits!(WithDeathAnimation: INotifyKilled, INotifyCrushed, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithDeathAnimationInfo => |info, _init| Some(Rc::new(WithDeathAnimation {
    state: ConditionalState::new(&info.base),
    crushed: Cell::new(false),
    info,
})));
conditional_simple!(WithDeathAnimation);

impl WithDeathAnimation {
    fn spawn(&self, self_: &ActorRef, sequence: &str, palette: PaletteRef) {
        let w = self_.world();
        let pos = self_.center_position();
        let image = self_.trait_::<RenderSprites>().get_image(self_);
        let e: EffectRef = SpriteEffect::new(
            &w,
            Box::new(move || pos),
            Rc::new(|| WAngle::ZERO),
            &image,
            sequence,
            palette,
            false,
            self.info.delay,
        );
        w.add_frame_end_task(Box::new(move |w| w.add_effect(e)));
    }
}

impl INotifyKilled for WithDeathAnimation {
    fn killed(&self, self_: &ActorRef, e: &AttackInfo) {
        if self.crushed.get() || self.state.is_trait_disabled() {
            return;
        }
        let info = &self.info;
        let palette = PaletteRef::resolve(
            Some(&info.death_sequence_palette),
            info.death_palette_is_player_palette,
            &self_.owner(),
        );
        if e.damage.damage_types.is_empty() {
            if let Some(f) = &info.fallback_sequence {
                self.spawn(self_, f, palette);
            }
            return;
        }
        let mut sequence = info.death_sequence.clone();
        if info.use_death_type_suffix {
            let Some(suffixes) = info
                .death_types
                .iter()
                .find(|(k, _)| e.damage.damage_types.contains(k))
                .map(|(_, v)| v)
            else {
                return;
            };
            let i = self_.world().shared_random.borrow_mut().next_max(suffixes.len() as i32);
            sequence.push_str(&suffixes[i as usize]);
        }
        self.spawn(self_, &sequence, palette);
    }
}

impl INotifyCrushed for WithDeathAnimation {
    fn on_crush(&self, self_: &ActorRef, _crusher: &ActorRef, _classes: BitSet<CrushClass>) {
        self.crushed.set(true);
        let info = &self.info;
        if let Some(s) = &info.crushed_sequence {
            let palette = PaletteRef::resolve(
                Some(&info.crushed_sequence_palette),
                info.crushed_palette_is_player_palette,
                &self_.owner(),
            );
            self.spawn(self_, s, palette);
        }
    }

    fn warn_crush(&self, _self_: &ActorRef, _crusher: &ActorRef, _classes: BitSet<CrushClass>) {}
}

/// `Traits/Render/WithMuzzleOverlay.cs`.
#[derive(Clone, Debug, Default, FieldLoad)]
pub struct WithMuzzleOverlayInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub ignore_offset: bool,
}

#[derive(rustora_engine::persist::Persist)]
struct MuzzleFlash {
    armament: Rc<Armament>,
    barrel: usize,
    visible: Rc<Cell<bool>>,
    animation: AnimationWithOffset,
}

pub struct WithMuzzleOverlay {
    info: Rc<WithMuzzleOverlayInfo>,
    state: ConditionalState,
    flashes: OnceCell<Vec<MuzzleFlash>>,
}

register_traits!(WithMuzzleOverlay: INotifyAttack, IRender, ITick, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithMuzzleOverlayInfo => |info, _init| Some(Rc::new(WithMuzzleOverlay {
    state: ConditionalState::new(&info.base),
    flashes: OnceCell::new(),
    info,
})));
conditional_simple!(WithMuzzleOverlay);

/// The flashes are created on first use; a loaded overlay creates them before it reads their state.
impl rustora_engine::persist::PersistState for WithMuzzleOverlay {
    fn save_state(&self, w: &mut rustora_engine::persist::SaveWriter) {
        self.state.save_state(w);
        let alive = w.current_actor.as_ref().is_some_and(|a| !a.disposed());
        match self.flashes.get().filter(|_| alive) {
            Some(f) => {
                w.bool(true);
                f.save_state(w);
            }
            None => w.bool(false),
        }
    }
    fn load_state(&self, r: &mut rustora_engine::persist::SaveReader) {
        self.state.load_state(r);
        if r.bool() {
            let actor = r.current_actor();
            self.flashes(&actor).load_state(r);
        }
    }
}

impl WithMuzzleOverlay {
    /// The count of muzzle flashes shown now.
    pub fn visible_flashes(&self) -> usize {
        self.flashes.get().map_or(0, |f| f.iter().filter(|f| f.visible.get()).count())
    }

    fn flashes(&self, self_: &ActorRef) -> &Vec<MuzzleFlash> {
        self.flashes.get_or_init(|| {
            let image = self_.trait_::<RenderSprites>().get_image(self_);
            let seqs = self_.world().map().sequences().clone();
            let mut out = Vec::new();
            for arm in self_.traits_implementing::<Armament>() {
                if arm.info.muzzle_sequence.is_none() {
                    continue;
                }
                let turret = self_
                    .traits_implementing::<crate::turreted::Turreted>()
                    .into_iter()
                    .find(|t| t.name() == arm.info.turret);
                let facing_trait = self_.trait_or_default::<dyn IFacing>();
                let facing: Rc<dyn Fn() -> WAngle> = match (turret, facing_trait) {
                    (Some(t), _) => Rc::new(move || t.world_orientation().yaw),
                    (None, Some(f)) => Rc::new(move || f.facing()),
                    (None, None) => Rc::new(|| WAngle::ZERO),
                };
                for barrel in 0..arm.barrels.len() {
                    let visible = Rc::new(Cell::new(false));
                    let animation = Animation::new(seqs.clone(), &image, Some(facing.clone()), None);
                    animation.is_decoration.set(true);
                    let (a, m, ignore) = (self_.clone(), arm.clone(), self.info.ignore_offset);
                    let center = self_.clone();
                    out.push(MuzzleFlash {
                        armament: arm.clone(),
                        barrel,
                        visible: visible.clone(),
                        animation: AnimationWithOffset {
                            animation,
                            offset_func: Some(Rc::new(move || {
                                if ignore {
                                    WVec::ZERO
                                } else {
                                    m.muzzle_offset(&a, &m.barrels[barrel])
                                }
                            })),
                            disable_func: None,
                            zoffset_func: Some(Rc::new(move |p| z_offset_from_center(&center, p, 2))),
                        },
                    });
                }
            }
            out
        })
    }
}

impl INotifyAttack for WithMuzzleOverlay {
    fn attacking(&self, self_: &ActorRef, _target: &Target, a: &Armament, barrel: &Barrel) {
        let Some(sequence) = &a.info.muzzle_sequence else {
            return;
        };
        let me = crate::util::trait_rc(self_, self);
        for (i, f) in self.flashes(self_).iter().enumerate() {
            if std::ptr::eq(Rc::as_ptr(&f.armament), a) && f.armament.barrels[f.barrel].same_as(barrel) {
                f.visible.set(true);
                f.animation
                    .animation
                    .play_then_saved(sequence, Rc::new(OverlayDone::Muzzle(me.clone(), i)));
            }
        }
    }

    fn preparing_attack(&self, _self_: &ActorRef, _target: &Target, _a: &Armament, _barrel: &Barrel) {}
}

impl ITick for WithMuzzleOverlay {
    fn tick(&self, self_: &ActorRef) {
        for f in self.flashes(self_) {
            if f.animation.animation.current_sequence().is_some() {
                f.animation.animation.tick();
            }
        }
    }
}

impl IRender for WithMuzzleOverlay {
    fn render(&self, self_: &ActorRef, out: &mut Vec<Renderable>) {
        if self.state.is_trait_disabled() {
            return;
        }
        for f in self.flashes(self_) {
            if f.visible.get() {
                let palette = PaletteRef::named(&f.armament.info.muzzle_palette);
                render_animation_with_offset(&f.animation, self_, &palette, out);
            }
        }
    }

    /// Muzzle flashes don't contribute to actor bounds.
    fn screen_bounds(&self, _self_: &ActorRef, _out: &mut Vec<rustora_engine::render::ScreenBounds>) {}
}

/// `Traits/Render/LeavesTrails.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct LeavesTrailsInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub image: Option<String>,
    pub sequences: Vec<String>,
    pub palette: String,
    pub terrain_types: IndexSet<String>,
    #[field(name = "Type")]
    pub trail_type: String,
    pub visible_through_fog: bool,
    pub trail_while_stationary: bool,
    pub stationary_interval: i32,
    pub trail_while_moving: bool,
    pub moving_interval: i32,
    pub start_delay: i32,
    pub offsets: Vec<WVec>,
    pub spawn_at_last_position: bool,
}

impl Default for LeavesTrailsInfo {
    fn default() -> Self {
        LeavesTrailsInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            image: None,
            sequences: vec!["idle".into()],
            palette: "effect".into(),
            terrain_types: IndexSet::default(),
            trail_type: "Cell".into(),
            visible_through_fog: false,
            trail_while_stationary: false,
            stationary_interval: 0,
            trail_while_moving: true,
            moving_interval: 0,
            start_delay: 0,
            offsets: vec![WVec::ZERO],
            spawn_at_last_position: true,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct LeavesTrails {
    info: Rc<LeavesTrailsInfo>,
    state: ConditionalState,
    cached_facing: Cell<WAngle>,
    cached_interval: Cell<i32>,
    cached_position: Cell<WPos>,
    ticks: Cell<i32>,
    offset: Cell<usize>,
    is_moving: Cell<bool>,
    previous_spawn: Cell<Option<(CPos, WAngle)>>,
}

register_traits!(LeavesTrails: ITick, INotifyAddedToWorld, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(LeavesTrailsInfo => |info, _init| Some(Rc::new(LeavesTrails {
    state: ConditionalState::new(&info.base),
    cached_facing: Cell::new(WAngle::ZERO),
    cached_interval: Cell::new(info.start_delay),
    cached_position: Cell::new(WPos::ZERO),
    ticks: Cell::new(0),
    offset: Cell::new(0),
    is_moving: Cell::new(false),
    previous_spawn: Cell::new(None),
    info,
})));

fn current_facing(self_: &ActorRef) -> WAngle {
    self_.trait_or_default::<dyn IFacing>().map_or(WAngle::ZERO, |f| f.facing())
}

impl ConditionalHooks for LeavesTrails {
    fn conditional(&self) -> &ConditionalState {
        &self.state
    }

    fn trait_enabled(&self, self_: &ActorRef) {
        self.cached_position.set(self_.center_position());
    }
}
conditional_plumbing!(LeavesTrails);

impl INotifyCreated for LeavesTrails {
    fn created(&self, self_: &ActorRef) {
        self.cached_facing.set(current_facing(self_));
        self.cached_position.set(self_.center_position());
        conditional_created(self, self_);
    }
}

impl INotifyAddedToWorld for LeavesTrails {
    fn added_to_world(&self, self_: &ActorRef) {
        self.cached_position.set(self_.center_position());
    }
}

impl ITick for LeavesTrails {
    fn tick(&self, self_: &ActorRef) {
        if !self_.is_in_world() || self.state.is_trait_disabled() {
            return;
        }
        let info = &self.info;
        let was_stationary = !self.is_moving.get();
        let is_moving = self_.center_position() != self.cached_position.get();
        self.is_moving.set(is_moving);
        if (is_moving && !info.trail_while_moving) || (!is_moving && !info.trail_while_stationary) {
            return;
        }
        if is_moving == was_stationary && info.start_delay > -1 {
            self.cached_interval.set(info.start_delay);
            self.ticks.set(0);
        }
        self.ticks.set(self.ticks.get() + 1);
        if self.ticks.get() < self.cached_interval.get() {
            return;
        }
        let w = self_.world();
        let map = w.map();
        let spawn_position = if info.spawn_at_last_position {
            self.cached_position.get()
        } else {
            self_.center_position()
        };
        let spawn_cell = map.cell_containing(spawn_position);
        if !map.contains(spawn_cell) {
            return;
        }
        let ty = map.terrain_type_info(spawn_cell).ty.clone();
        self.offset.set(if self.offset.get() + 1 >= info.offsets.len() {
            0
        } else {
            self.offset.get() + 1
        });
        if info.terrain_types.is_empty() || info.terrain_types.contains(ty.as_str()) {
            let mut spawn_facing = if info.spawn_at_last_position {
                self.cached_facing.get()
            } else {
                current_facing(self_)
            };
            if let Some((cell, facing)) = self.previous_spawn.get()
                && cell == spawn_cell
            {
                spawn_facing = facing;
            }
            let pos = if info.trail_type == "CenterPosition" {
                let body = self_.trait_::<BodyOrientation>();
                let rotated = info.offsets[self.offset.get()].rotate(&body.quantize_orientation(self_.orientation()));
                spawn_position + body.local_to_world(rotated)
            } else {
                map.center_of_cell(spawn_cell)
            };
            let i = w.local_random.borrow_mut().next_max(info.sequences.len() as i32);
            let e: EffectRef = SpriteEffect::new(
                &w,
                Box::new(move || pos),
                Rc::new(move || spawn_facing),
                info.image.as_deref().unwrap_or_default(),
                &info.sequences[i as usize],
                PaletteRef::named(&info.palette),
                info.visible_through_fog,
                0,
            );
            w.add_frame_end_task(Box::new(move |w| w.add_effect(e)));
            self.previous_spawn.set(Some((spawn_cell, spawn_facing)));
        }
        self.cached_position.set(self_.center_position());
        self.cached_facing.set(current_facing(self_));
        self.ticks.set(0);
        self.cached_interval.set(if is_moving {
            info.moving_interval
        } else {
            info.stationary_interval
        });
    }
}

/// `Traits/Render/Contrail.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct ContrailInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub offset: WVec,
    #[field(name = "ZOffset")]
    pub z_offset: i32,
    pub trail_length: i32,
    pub trail_delay: i32,
    pub start_width: WDist,
    pub end_width: Option<WDist>,
    pub start_color: Color,
    pub start_color_use_player_color: bool,
    pub start_color_alpha: i32,
    pub end_color: Option<Color>,
    pub end_color_use_player_color: bool,
    pub end_color_alpha: i32,
}

impl Default for ContrailInfo {
    fn default() -> Self {
        ContrailInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            offset: WVec::ZERO,
            z_offset: 0,
            trail_length: 25,
            trail_delay: 0,
            start_width: WDist::new(64),
            end_width: None,
            start_color: Color::from_argb(255, 255, 255, 255),
            start_color_use_player_color: true,
            start_color_alpha: 255,
            end_color: None,
            end_color_use_player_color: false,
            end_color_alpha: 0,
        }
    }
}

impl ContrailInfo {
    fn create_trail(&self, self_: &ActorRef) -> SharedContrail {
        let with_alpha = |a: i32, c: Color| Color::from_argb(a as u8, c.r(), c.g(), c.b());
        let start = with_alpha(self.start_color_alpha, self.start_color);
        let end = with_alpha(self.end_color_alpha, self.end_color.unwrap_or(start));
        let use_player_end = if self.end_color.is_none() {
            self.start_color_use_player_color
        } else {
            self.end_color_use_player_color
        };
        Rc::new(RefCell::new(Contrail::new(
            self_.clone(),
            (start, self.start_color_use_player_color),
            (end, use_player_end),
            self.start_width,
            self.end_width.unwrap_or(self.start_width),
            self.trail_length,
            self.trail_delay,
            self.z_offset,
        )))
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct ContrailTrait {
    info: Rc<ContrailInfo>,
    state: ConditionalState,
    #[persist(skip)]
    trail: RefCell<SharedContrail>,
}

register_traits!(ContrailTrait: ITick, IRender, INotifyAddedToWorld, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(ContrailInfo => |info, init| Some(Rc::new(ContrailTrait {
    state: ConditionalState::new(&info.base),
    trail: RefCell::new(info.create_trail(&init.self_)),
    info,
})));
conditional_simple!(ContrailTrait);

impl ITick for ContrailTrait {
    fn tick(&self, self_: &ActorRef) {
        let body = self_.trait_::<BodyOrientation>();
        let local = self.info.offset.rotate(&body.quantize_orientation(self_.orientation()));
        self.trail
            .borrow()
            .borrow_mut()
            .update(self_.center_position() + body.local_to_world(local));
    }
}

impl IRender for ContrailTrait {
    fn render(&self, _self_: &ActorRef, out: &mut Vec<Renderable>) {
        if !self.state.is_trait_disabled() {
            self.trail.borrow().borrow().render(None, out);
        }
    }

    /// Contrails don't contribute to actor bounds.
    fn screen_bounds(&self, _self_: &ActorRef, _out: &mut Vec<rustora_engine::render::ScreenBounds>) {}
}

impl INotifyAddedToWorld for ContrailTrait {
    fn added_to_world(&self, self_: &ActorRef) {
        *self.trail.borrow_mut() = self.info.create_trail(self_);
    }
}

/// `Traits/Render/WithDamageOverlay.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithDamageOverlayInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    pub image: String,
    pub idle_sequence: String,
    pub loop_sequence: String,
    pub end_sequence: String,
    pub offset: WVec,
    pub palette: Option<String>,
    pub is_player_palette: bool,
    pub damage_types: BitSet<DamageTypeTag>,
    pub minimum_damage_state: DamageState,
    pub maximum_damage_state: DamageState,
}

impl Default for WithDamageOverlayInfo {
    fn default() -> Self {
        WithDamageOverlayInfo {
            instance_name: None,
            image: "smoke_m".into(),
            idle_sequence: "idle".into(),
            loop_sequence: "loop".into(),
            end_sequence: "end".into(),
            offset: WVec::ZERO,
            palette: None,
            is_player_palette: false,
            damage_types: BitSet::default(),
            minimum_damage_state: DamageState::HEAVY,
            maximum_damage_state: DamageState::DEAD,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithDamageOverlay {
    info: Rc<WithDamageOverlayInfo>,
    anim: Rc<Animation>,
    is_smoking: Rc<Cell<bool>>,
}

register_traits!(WithDamageOverlay: INotifyDamage, INotifyCreated);
info_impl!(WithDamageOverlayInfo => |info, init| Some(Rc::new(WithDamageOverlay {
    anim: Animation::new(init.world().map().sequences().clone(), &info.image, None, None),
    is_smoking: Rc::new(Cell::new(false)),
    info,
})));

impl INotifyCreated for WithDamageOverlay {
    fn created(&self, self_: &ActorRef) {
        let rs = self_.trait_::<RenderSprites>();
        let body = self_.trait_or_default::<BodyOrientation>();
        let offset = self.info.offset;
        let offset_func: Option<Rc<dyn Fn() -> WVec>> = match body {
            Some(b) if offset != WVec::ZERO => {
                let a = self_.clone();
                Some(Rc::new(move || {
                    b.local_to_world(offset.rotate(&b.quantize_orientation(a.orientation())))
                }))
            }
            _ => None,
        };
        let smoking = self.is_smoking.clone();
        rs.add(
            AnimationWithOffset {
                animation: self.anim.clone(),
                offset_func,
                disable_func: Some(Rc::new(move || !smoking.get())),
                zoffset_func: None,
            },
            self.info.palette.clone(),
            self.info.is_player_palette,
        );
    }
}

impl INotifyDamage for WithDamageOverlay {
    fn damaged(&self, _self_: &ActorRef, e: &AttackInfo) {
        let info = &self.info;
        if !info.damage_types.is_empty() && !e.damage.damage_types.overlaps(&info.damage_types) {
            return;
        }
        if self.is_smoking.get()
            || e.damage.value < 0
            || e.damage_state < info.minimum_damage_state
            || e.damage_state > info.maximum_damage_state
        {
            return;
        }
        self.is_smoking.set(true);
        let me = crate::util::trait_rc(_self_, self);
        self.anim
            .play_then_saved(&info.idle_sequence, Rc::new(SmokeStage { overlay: me, stage: 0 }));
    }
}

/// `Traits/Modifiers/WithColoredOverlay.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithColoredOverlayInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub color: Color,
}

impl Default for WithColoredOverlayInfo {
    fn default() -> Self {
        WithColoredOverlayInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            color: Color::from_argb(128, 128, 0, 0),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithColoredOverlay {
    info: Rc<WithColoredOverlayInfo>,
    state: ConditionalState,
}

register_traits!(WithColoredOverlay: IRenderModifier, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithColoredOverlayInfo => |info, _init| Some(Rc::new(WithColoredOverlay {
    state: ConditionalState::new(&info.base),
    info,
})));
conditional_simple!(WithColoredOverlay);

impl IRenderModifier for WithColoredOverlay {
    fn modify_render(&self, _self_: &ActorRef, renderables: &mut Vec<Renderable>) {
        if self.state.is_trait_disabled() {
            return;
        }
        let (tint, alpha) = normalized_color(self.info.color);
        let mut out = Vec::with_capacity(renderables.len() * 2);
        for r in renderables.drain(..) {
            let overlay = match &r {
                Renderable::Sprite(s) if !s.is_decoration => {
                    let mut o = s.clone();
                    o.replace_color = Some(tint);
                    o.alpha = alpha;
                    Some(Renderable::Sprite(o))
                }
                _ => None,
            };
            out.push(r);
            out.extend(overlay);
        }
        *renderables = out;
    }
}

/// `Traits/Render/WithShadow.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithShadowInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub shadow_color: Color,
    pub offset: WVec,
    #[field(name = "ZOffset")]
    pub z_offset: i32,
}

impl Default for WithShadowInfo {
    fn default() -> Self {
        WithShadowInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            shadow_color: Color::from_argb(140, 0, 0, 0),
            offset: WVec::ZERO,
            z_offset: -5,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithShadow {
    info: Rc<WithShadowInfo>,
    state: ConditionalState,
}

register_traits!(WithShadow: IRenderModifier, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithShadowInfo => |info, _init| Some(Rc::new(WithShadow {
    state: ConditionalState::new(&info.base),
    info,
})));
conditional_simple!(WithShadow);

impl IRenderModifier for WithShadow {
    fn modify_render(&self, self_: &ActorRef, renderables: &mut Vec<Renderable>) {
        if self.state.is_trait_disabled() {
            return;
        }
        let height = self_.world().map().distance_above_terrain(self_.center_position()).length;
        let (tint, alpha) = normalized_color(self.info.shadow_color);
        let mut shadows: Vec<Renderable> = renderables
            .iter()
            .filter_map(|r| match r {
                Renderable::Sprite(s) if !s.is_decoration => {
                    let mut o = s.clone();
                    o.replace_color = Some(tint);
                    o.alpha = alpha;
                    o.pos = o.pos + self.info.offset - WVec::new(0, 0, height);
                    o.z_offset += height + self.info.z_offset;
                    o.is_decoration = true;
                    Some(Renderable::Sprite(o))
                }
                _ => None,
            })
            .collect();
        shadows.append(renderables);
        *renderables = shadows;
    }

    fn modify_screen_bounds(&self, self_: &ActorRef, bounds: &mut Vec<rustora_engine::render::ScreenBounds>) {
        if self.state.is_trait_disabled() {
            return;
        }
        let height = self_.world().map().distance_above_terrain(self_.center_position()).length;
        let offset = self.info.offset - WVec::new(0, 0, height);
        let shadows: Vec<_> = bounds
            .iter()
            .map(|b| rustora_engine::render::ScreenBounds::Shifted {
                inner: Box::new(b.clone()),
                offset,
            })
            .collect();
        bounds.extend(shadows);
    }
}

/// `Traits/Render/WithResupplyAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithResupplyAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub sequence: String,
    pub body: String,
    pub play_animation_on: Vec<String>,
}

impl Default for WithResupplyAnimationInfo {
    fn default() -> Self {
        WithResupplyAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            sequence: "active".into(),
            body: "body".into(),
            play_animation_on: vec!["Rearm".into(), "Repair".into()],
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithResupplyAnimation {
    info: Rc<WithResupplyAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
    state: ConditionalState,
    anim_playing: Cell<bool>,
    repairing: Cell<bool>,
    rearming: Cell<bool>,
}

register_traits!(WithResupplyAnimation: INotifyResupply, ITick, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithResupplyAnimationInfo => |info, init| Some(Rc::new(WithResupplyAnimation {
    wsb: body_named(&init.self_, &info.body),
    state: ConditionalState::new(&info.base),
    anim_playing: Cell::new(false),
    repairing: Cell::new(false),
    rearming: Cell::new(false),
    info,
})));

impl ConditionalHooks for WithResupplyAnimation {
    fn conditional(&self) -> &ConditionalState {
        &self.state
    }

    fn trait_disabled(&self, self_: &ActorRef) {
        self.repairing.set(false);
        self.rearming.set(false);
        self.anim_playing.set(false);
        self.wsb.cancel_custom_animation(self_);
    }
}
conditional_plumbing!(WithResupplyAnimation);

impl INotifyCreated for WithResupplyAnimation {
    fn created(&self, self_: &ActorRef) {
        conditional_created(self, self_);
    }
}

impl ITick for WithResupplyAnimation {
    fn tick(&self, self_: &ActorRef) {
        if self.state.is_trait_disabled() {
            return;
        }
        let on = |s: &str| self.info.play_animation_on.iter().any(|t| t == s);
        let active = (self.repairing.get() && on("Repair")) || (self.rearming.get() && on("Rearm"));
        if !self.anim_playing.get() && active {
            self.wsb.play_custom_animation_repeating(self_, &self.info.sequence);
            self.anim_playing.set(true);
        } else if self.anim_playing.get() && !active {
            self.wsb.cancel_custom_animation(self_);
            self.anim_playing.set(false);
        }
        self.repairing.set(false);
        self.rearming.set(false);
    }
}

impl INotifyResupply for WithResupplyAnimation {
    fn before_resupply(&self, _self_: &ActorRef, _target: &ActorRef, types: u8) {
        self.resupply_tick(_self_, _target, types);
    }

    fn resupply_tick(&self, _self_: &ActorRef, _target: &ActorRef, types: u8) {
        self.repairing.set(types & RESUPPLY_REPAIR != 0);
        self.rearming.set(types & RESUPPLY_REARM != 0);
    }
}

/// `Traits/Render/WithParachute.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithParachuteInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub image: Option<String>,
    pub opening_sequence: Option<String>,
    pub sequence: Option<String>,
    pub closing_sequence: Option<String>,
    pub palette: String,
    pub is_player_palette: bool,
    pub offset: WVec,
    pub shadow_image: Option<String>,
    pub shadow_sequence: Option<String>,
    pub shadow_color: Color,
    pub shadow_offset: WVec,
    #[field(name = "ShadowZOffset")]
    pub shadow_z_offset: i32,
}

impl Default for WithParachuteInfo {
    fn default() -> Self {
        WithParachuteInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            image: None,
            opening_sequence: None,
            sequence: None,
            closing_sequence: None,
            palette: "player".into(),
            is_player_palette: true,
            offset: WVec::new(0, 0, 384),
            shadow_image: None,
            shadow_sequence: None,
            shadow_color: Color::from_argb(140, 0, 0, 0),
            shadow_offset: WVec::new(0, 128, 0),
            shadow_z_offset: 0,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithParachute {
    info: Rc<WithParachuteInfo>,
    state: ConditionalState,
    shadow: Option<Rc<Animation>>,
    overlay: Option<Rc<Animation>>,
    render_prolonged: Rc<Cell<bool>>,
}

register_traits!(WithParachute: ITick, IRender, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithParachuteInfo => |info, init| {
    let self_ = init.self_.clone();
    let seqs = init.world().map().sequences().clone();
    let shadow = info.shadow_image.as_ref().map(|image| {
        let s = Animation::new(seqs.clone(), image, None, None);
        s.play_repeating(info.shadow_sequence.as_deref().unwrap_or_default());
        s
    });
    let overlay = info.image.as_ref().map(|image| Animation::new(seqs.clone(), image, None, None));
    let render_prolonged = Rc::new(Cell::new(false));
    let t = Rc::new_cyclic(|me: &std::rc::Weak<WithParachute>| {
        if let Some(anim) = &overlay {
            let body = self_.trait_::<BodyOrientation>();
            let (a, c, off) = (self_.clone(), self_.clone(), info.offset);
            let (m, prolonged) = (me.clone(), render_prolonged.clone());
            self_.trait_::<RenderSprites>().add(
                AnimationWithOffset {
                    animation: anim.clone(),
                    offset_func: Some(Rc::new(move || body.local_to_world(off.rotate(&body.quantize_orientation(a.orientation()))))),
                    disable_func: Some(Rc::new(move || m.upgrade().is_some_and(|t| t.state.is_trait_disabled()) && !prolonged.get())),
                    zoffset_func: Some(Rc::new(move |p| z_offset_from_center(&c, p, 1))),
                },
                Some(info.palette.clone()),
                info.is_player_palette,
            );
        }
        WithParachute {
            state: ConditionalState::new(&info.base),
            shadow,
            overlay,
            render_prolonged,
            info: info.clone(),
        }
    });
    Some(t)
});

impl ConditionalHooks for WithParachute {
    fn conditional(&self) -> &ConditionalState {
        &self.state
    }

    fn trait_enabled(&self, self_: &ActorRef) {
        let Some(anim) = &self.overlay else { return };
        anim.play_then_saved(
            self.info.opening_sequence.as_deref().unwrap_or_default(),
            Rc::new(ParachuteOpened(crate::util::trait_rc(self_, self))),
        );
    }

    fn trait_disabled(&self, self_: &ActorRef) {
        let Some(anim) = &self.overlay else { return };
        self.render_prolonged.set(true);
        let after = AfterAnim::saved(OverlayDone::Parachute(crate::util::trait_rc(self_, self)));
        match self.info.closing_sequence.as_deref().filter(|c| !c.is_empty()) {
            Some(c) => anim.play_then_after(c, Some(after)),
            None => anim.play_backwards_then_after(self.info.opening_sequence.as_deref().unwrap_or_default(), Some(after)),
        }
    }
}
conditional_plumbing!(WithParachute);

impl INotifyCreated for WithParachute {
    fn created(&self, self_: &ActorRef) {
        conditional_created(self, self_);
    }
}

impl ITick for WithParachute {
    fn tick(&self, _self_: &ActorRef) {
        if let Some(s) = &self.shadow {
            s.tick();
        }
    }
}

impl IRender for WithParachute {
    fn render(&self, self_: &ActorRef, out: &mut Vec<Renderable>) {
        let Some(shadow) = &self.shadow else { return };
        if self.state.is_trait_disabled() || self_.is_dead() || !self_.is_in_world() {
            return;
        }
        let center = self_.center_position();
        let dat = self_.world().map().distance_above_terrain(center).length;
        let (tint, alpha) = normalized_color(self.info.shadow_color);
        let first = out.len();
        rustora_engine::render::render_animation(
            shadow,
            center - WVec::new(0, 0, dat),
            self.info.shadow_offset,
            self.info.shadow_z_offset,
            &PaletteRef::named(&self.info.palette),
            out,
        );
        for r in &mut out[first..] {
            if let Renderable::Sprite(s) = r {
                s.replace_color = Some(tint);
                s.alpha = alpha;
                s.is_decoration = true;
            }
        }
    }

    /// Without the `FogObscures` check of C#: the scene draws only the actors that the viewer can see.
    fn screen_bounds(&self, self_: &ActorRef, out: &mut Vec<rustora_engine::render::ScreenBounds>) {
        let Some(shadow) = &self.shadow else { return };
        if self.state.is_trait_disabled() || self_.is_dead() || !self_.is_in_world() {
            return;
        }
        let Some(sequence) = shadow.current_sequence() else { return };
        let center = self_.center_position();
        let dat = self_.world().map().distance_above_terrain(center).length;
        out.push(rustora_engine::render::ScreenBounds::Animation {
            pos: center - WVec::new(0, 0, dat),
            offset: self.info.shadow_offset,
            sequence,
        });
    }
}

/// `Traits/Render/WithTurretAttackAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithTurretAttackAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub armament: String,
    pub turret: String,
    pub sequence: Option<String>,
    pub delay: i32,
    pub delay_relative_to: String,
}

impl Default for WithTurretAttackAnimationInfo {
    fn default() -> Self {
        WithTurretAttackAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            armament: "primary".into(),
            turret: "primary".into(),
            sequence: None,
            delay: 0,
            delay_relative_to: "Preparation".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithTurretAttackAnimation {
    info: Rc<WithTurretAttackAnimationInfo>,
    state: ConditionalState,
    tick: Cell<i32>,
}

register_traits!(WithTurretAttackAnimation: ITick, INotifyAttack, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithTurretAttackAnimationInfo => |info, _init| Some(Rc::new(WithTurretAttackAnimation {
    state: ConditionalState::new(&info.base),
    tick: Cell::new(0),
    info,
})));
conditional_simple!(WithTurretAttackAnimation);

impl WithTurretAttackAnimation {
    fn play(&self, self_: &ActorRef) {
        if let Some(seq) = self.info.sequence.as_deref().filter(|s| !s.is_empty())
            && let Some(t) = self_
                .traits_implementing::<crate::conditions::WithSpriteTurret>()
                .into_iter()
                .find(|t| t.info.turret == self.info.turret)
        {
            t.play_custom_animation(self_, seq);
        }
    }

    fn notify(&self, self_: &ActorRef, a: &Armament, relative_to: &str) {
        if self.state.is_trait_disabled() || a.info.name != self.info.armament || self.info.delay_relative_to != relative_to {
            return;
        }
        if self.info.delay > 0 {
            self.tick.set(self.info.delay);
        } else {
            self.play(self_);
        }
    }
}

impl INotifyAttack for WithTurretAttackAnimation {
    fn attacking(&self, self_: &ActorRef, _target: &Target, a: &Armament, _barrel: &Barrel) {
        self.notify(self_, a, "Attack");
    }

    fn preparing_attack(&self, self_: &ActorRef, _target: &Target, a: &Armament, _barrel: &Barrel) {
        self.notify(self_, a, "Preparation");
    }
}

impl ITick for WithTurretAttackAnimation {
    fn tick(&self, self_: &ActorRef) {
        if !self.state.is_trait_disabled() && self.info.delay > 0 {
            self.tick.set(self.tick.get() - 1);
            if self.tick.get() == 0 {
                self.play(self_);
            }
        }
    }
}

/// `Traits/Render/WithTeslaChargeAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithTeslaChargeAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    pub charge_sequence: String,
    pub body: String,
}

impl Default for WithTeslaChargeAnimationInfo {
    fn default() -> Self {
        WithTeslaChargeAnimationInfo {
            instance_name: None,
            charge_sequence: "active".into(),
            body: "body".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithTeslaChargeAnimation {
    info: Rc<WithTeslaChargeAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
}

register_traits!(WithTeslaChargeAnimation: INotifyTeslaCharging);
info_impl!(WithTeslaChargeAnimationInfo => |info, init| Some(Rc::new(WithTeslaChargeAnimation { wsb: body_named(&init.self_, &info.body), info })));

impl INotifyTeslaCharging for WithTeslaChargeAnimation {
    fn charging(&self, self_: &ActorRef, _target: &Target) {
        self.wsb.play_custom_animation(self_, &self.info.charge_sequence, None);
    }
}

/// `Traits/Render/WithSupportPowerActivationAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithSupportPowerActivationAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub sequence: String,
    pub body: String,
}

impl Default for WithSupportPowerActivationAnimationInfo {
    fn default() -> Self {
        WithSupportPowerActivationAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            sequence: "active".into(),
            body: "body".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithSupportPowerActivationAnimation {
    info: Rc<WithSupportPowerActivationAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
    state: ConditionalState,
}

register_traits!(WithSupportPowerActivationAnimation: INotifySupportPower, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithSupportPowerActivationAnimationInfo => |info, init| Some(Rc::new(WithSupportPowerActivationAnimation {
    wsb: body_named(&init.self_, &info.body),
    state: ConditionalState::new(&info.base),
    info,
})));

impl ConditionalHooks for WithSupportPowerActivationAnimation {
    fn conditional(&self) -> &ConditionalState {
        &self.state
    }

    fn trait_disabled(&self, self_: &ActorRef) {
        self.wsb.cancel_custom_animation(self_);
    }
}
conditional_plumbing!(WithSupportPowerActivationAnimation);

impl INotifyCreated for WithSupportPowerActivationAnimation {
    fn created(&self, self_: &ActorRef) {
        conditional_created(self, self_);
    }
}

impl INotifySupportPower for WithSupportPowerActivationAnimation {
    fn charged(&self, _self_: &ActorRef) {}

    fn activated(&self, self_: &ActorRef) {
        if !self.state.is_trait_disabled() {
            self.wsb.play_custom_animation(self_, &self.info.sequence, None);
        }
    }
}

/// `Traits/Render/WithLandingCraftAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithLandingCraftAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    pub open_terrain_types: IndexSet<String>,
    pub open_sequence: String,
    pub close_sequence: String,
    pub unload_sequence: String,
    pub body: String,
}

impl Default for WithLandingCraftAnimationInfo {
    fn default() -> Self {
        WithLandingCraftAnimationInfo {
            instance_name: None,
            open_terrain_types: IndexSet::from_iter(["Clear".to_string()]),
            open_sequence: "open".into(),
            close_sequence: "close".into(),
            unload_sequence: "unload".into(),
            body: "body".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithLandingCraftAnimation {
    info: Rc<WithLandingCraftAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
    open: Cell<bool>,
}

register_traits!(WithLandingCraftAnimation: ITick);
info_impl!(WithLandingCraftAnimationInfo => |info, init| Some(Rc::new(WithLandingCraftAnimation { wsb: body_named(&init.self_, &info.body), info, open: Cell::new(false) })));

impl WithLandingCraftAnimation {
    fn should_be_open(&self, self_: &ActorRef) -> bool {
        let w = self_.world();
        let map = w.map();
        if self_.trait_::<dyn IMove>().current_movement_types() != 0 || map.distance_above_terrain(self_.center_position()).length > 0 {
            return false;
        }
        self_
            .trait_::<crate::cargo::Cargo>()
            .current_adjacent_cells()
            .iter()
            .any(|&c| map.contains(c) && self.info.open_terrain_types.contains(map.terrain_type_info(c).ty.as_str()))
    }
}

impl ITick for WithLandingCraftAnimation {
    fn tick(&self, self_: &ActorRef) {
        let body = &self.wsb;
        let anim = &body.default_animation;
        if self.should_be_open(self_) {
            if !self.open.get() && anim.has_sequence(&self.info.open_sequence) {
                self.open.set(true);
                body.play_custom_animation(
                    self_,
                    &self.info.open_sequence,
                    Some(AfterAnim::saved(PlayIfHasSequence {
                        body: body.clone(),
                        actor: self_.clone(),
                        sequence: self.info.unload_sequence.clone(),
                    })),
                );
            }
        } else if self.open.get() && anim.has_sequence(&self.info.close_sequence) {
            self.open.set(false);
            body.play_custom_animation(self_, &self.info.close_sequence, None);
        }
    }
}

/// `Traits/Render/WithCrateBody.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithCrateBodyInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    pub xmas_images: Vec<String>,
    pub water_terrain_types: IndexSet<String>,
    pub idle_sequence: String,
    pub water_sequence: Option<String>,
    pub land_sequence: Option<String>,
}

impl Default for WithCrateBodyInfo {
    fn default() -> Self {
        WithCrateBodyInfo {
            instance_name: None,
            xmas_images: Vec::new(),
            water_terrain_types: IndexSet::from_iter(["Water".to_string()]),
            idle_sequence: "idle".into(),
            water_sequence: None,
            land_sequence: None,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithCrateBody {
    info: Rc<WithCrateBodyInfo>,
    anim: Rc<Animation>,
}

register_traits!(WithCrateBody: INotifyParachute, INotifyAddedToWorld);
info_impl!(WithCrateBodyInfo => |info, init| {
    let self_ = &init.self_;
    let rs = self_.trait_::<RenderSprites>();
    let anim = Animation::new(init.world().map().sequences().clone(), &rs.get_image(self_), None, None);
    anim.play(&info.idle_sequence);
    rs.add(
        AnimationWithOffset { animation: anim.clone(), offset_func: None, disable_func: None, zoffset_func: None },
        None,
        false,
    );
    Some(Rc::new(WithCrateBody { info, anim }))
});

impl WithCrateBody {
    fn play_sequence(&self, self_: &ActorRef) {
        let w = self_.world();
        let on_water = self
            .info
            .water_terrain_types
            .contains(w.map().terrain_type_info(self_.location()).ty.as_str());
        let sequence = if on_water {
            &self.info.water_sequence
        } else {
            &self.info.land_sequence
        };
        if let Some(s) = sequence.as_deref().filter(|s| !s.is_empty()) {
            self.anim.play_repeating(s);
        }
    }
}

impl INotifyAddedToWorld for WithCrateBody {
    fn added_to_world(&self, self_: &ActorRef) {
        let a = self_.clone();
        let (info, anim) = (self.info.clone(), self.anim.clone());
        self_.world().add_frame_end_task(Box::new(move |_w| {
            if !crate::util::is_at_ground_level(&a) {
                return;
            }
            WithCrateBody { info, anim }.play_sequence(&a);
        }));
    }
}

impl INotifyParachute for WithCrateBody {
    fn on_parachute(&self, _self_: &ActorRef) {}

    fn on_landed(&self, self_: &ActorRef) {
        self.play_sequence(self_);
    }
}

/// `Traits/Render/WithIdleAnimation.cs`. The interval draws from the shared random.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithIdleAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub sequences: Vec<String>,
    pub interval: Vec<i32>,
    pub body: String,
}

impl Default for WithIdleAnimationInfo {
    fn default() -> Self {
        WithIdleAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            sequences: vec!["active".into()],
            interval: vec![750],
            body: "body".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithIdleAnimation {
    info: Rc<WithIdleAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
    state: ConditionalState,
    ticks: Cell<i32>,
}

register_traits!(WithIdleAnimation: ITick, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithIdleAnimationInfo => |info, init| {
    let w = init.world();
    let ticks = crate::util::random_in_range(&mut w.shared_random.borrow_mut(), &info.interval);
    Some(Rc::new(WithIdleAnimation { wsb: body_named(&init.self_, &info.body), state: ConditionalState::new(&info.base), ticks: Cell::new(ticks), info }))
});
conditional_plumbing!(WithIdleAnimation);

impl ConditionalHooks for WithIdleAnimation {
    fn conditional(&self) -> &ConditionalState {
        &self.state
    }

    fn trait_disabled(&self, self_: &ActorRef) {
        self.wsb.cancel_custom_animation(self_);
    }
}

impl INotifyCreated for WithIdleAnimation {
    fn created(&self, self_: &ActorRef) {
        conditional_created(self, self_);
    }
}

impl ITick for WithIdleAnimation {
    fn tick(&self, self_: &ActorRef) {
        if self.state.is_trait_disabled() {
            return;
        }
        self.ticks.set(self.ticks.get() - 1);
        if self.ticks.get() <= 0 {
            let w = self_.world();
            if !self.info.sequences.is_empty() {
                let i = w.local_random.borrow_mut().next_max(self.info.sequences.len() as i32) as usize;
                self.wsb.play_custom_animation(self_, &self.info.sequences[i], None);
            }
            self.ticks
                .set(crate::util::random_in_range(&mut w.shared_random.borrow_mut(), &self.info.interval));
        }
    }
}

/// `Traits/Render/WithMoveAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithMoveAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub move_sequence: String,
    pub body: String,
    pub valid_movement_types: Vec<String>,
}

impl Default for WithMoveAnimationInfo {
    fn default() -> Self {
        WithMoveAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            move_sequence: "move".into(),
            body: "body".into(),
            valid_movement_types: vec!["Horizontal".into()],
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithMoveAnimation {
    info: Rc<WithMoveAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
    state: ConditionalState,
    valid_types: u8,
}

register_traits!(WithMoveAnimation: INotifyMoving, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithMoveAnimationInfo => |info, init| {
    use crate::locomotor::movement_type;
    let valid_types = info.valid_movement_types.iter().fold(movement_type::NONE, |acc, t| {
        acc | match t.trim() {
            "Horizontal" => movement_type::HORIZONTAL,
            "Vertical" => movement_type::VERTICAL,
            "Turn" => movement_type::TURN,
            _ => movement_type::NONE,
        }
    });
    Some(Rc::new(WithMoveAnimation { wsb: body_named(&init.self_, &info.body), state: ConditionalState::new(&info.base), valid_types, info }))
});
conditional_plumbing!(WithMoveAnimation);

impl WithMoveAnimation {
    fn update_animation(&self, self_: &ActorRef, types: u8) {
        let body = &self.wsb;
        let play = !self.state.is_trait_disabled() && types & self.valid_types != 0;
        let current = body.default_animation.current_sequence().map(|s| s.name.clone());
        let playing = current.as_deref() == Some(self.info.move_sequence.as_str());
        if !play && playing {
            body.cancel_custom_animation(self_);
            return;
        }
        if play && !playing {
            body.play_custom_animation_repeating(self_, &self.info.move_sequence);
        }
    }

    fn current_types(self_: &ActorRef) -> u8 {
        self_.trait_or_default::<dyn IMove>().map_or(0, |m| m.current_movement_types())
    }
}

impl ConditionalHooks for WithMoveAnimation {
    fn conditional(&self) -> &ConditionalState {
        &self.state
    }

    fn trait_enabled(&self, self_: &ActorRef) {
        let me = self_
            .traits_implementing::<WithMoveAnimation>()
            .into_iter()
            .find(|t| std::ptr::eq(Rc::as_ptr(t), self));
        let a = self_.clone();
        self_.world().add_frame_end_task(Box::new(move |_| {
            if let Some(me) = me {
                me.update_animation(&a, Self::current_types(&a));
            }
        }));
    }

    fn trait_disabled(&self, self_: &ActorRef) {
        self.update_animation(self_, Self::current_types(self_));
    }
}

impl INotifyCreated for WithMoveAnimation {
    fn created(&self, self_: &ActorRef) {
        conditional_created(self, self_);
    }
}

impl INotifyMoving for WithMoveAnimation {
    fn movement_type_changed(&self, self_: &ActorRef, ty: u8) {
        self.update_animation(self_, ty);
    }
}

/// `Traits/Render/WithAttackAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithAttackAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub armament: String,
    pub sequence: Option<String>,
    pub delay: i32,
    pub delay_relative_to: String,
    pub body: String,
}

impl Default for WithAttackAnimationInfo {
    fn default() -> Self {
        WithAttackAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            armament: "primary".into(),
            sequence: None,
            delay: 0,
            delay_relative_to: "Preparation".into(),
            body: "body".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithAttackAnimation {
    info: Rc<WithAttackAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
    state: ConditionalState,
    tick: Cell<i32>,
}

register_traits!(WithAttackAnimation: ITick, INotifyAttack, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithAttackAnimationInfo => |info, init| Some(Rc::new(WithAttackAnimation {
    wsb: body_named(&init.self_, &info.body),
    state: ConditionalState::new(&info.base),
    tick: Cell::new(0),
    info,
})));
conditional_simple!(WithAttackAnimation);

impl WithAttackAnimation {
    fn play(&self, self_: &ActorRef) {
        let body = &self.wsb;
        if !self.state.is_trait_disabled()
            && !body.is_trait_disabled()
            && let Some(seq) = self.info.sequence.as_deref().filter(|s| !s.is_empty())
        {
            body.play_custom_animation(self_, seq, None);
        }
    }

    fn notify(&self, self_: &ActorRef, a: &Armament, relative_to: &str) {
        if a.info.name != self.info.armament || self.info.delay_relative_to != relative_to {
            return;
        }
        if self.info.delay > 0 {
            self.tick.set(self.info.delay);
        } else {
            self.play(self_);
        }
    }
}

impl INotifyAttack for WithAttackAnimation {
    fn attacking(&self, self_: &ActorRef, _target: &Target, a: &Armament, _barrel: &Barrel) {
        self.notify(self_, a, "Attack");
    }

    fn preparing_attack(&self, self_: &ActorRef, _target: &Target, a: &Armament, _barrel: &Barrel) {
        self.notify(self_, a, "Preparation");
    }
}

impl ITick for WithAttackAnimation {
    fn tick(&self, self_: &ActorRef) {
        if self.info.delay > 0 {
            self.tick.set(self.tick.get() - 1);
            if self.tick.get() == 0 {
                self.play(self_);
            }
        }
    }
}

/// `Traits/Render/WithAttackOverlay.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithAttackOverlayInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    pub armament: Option<String>,
    #[field(require)]
    pub sequence: String,
    pub palette: Option<String>,
    pub is_player_palette: bool,
    pub is_decoration: bool,
    pub delay: i32,
    pub delay_relative_to: String,
}

impl Default for WithAttackOverlayInfo {
    fn default() -> Self {
        WithAttackOverlayInfo {
            instance_name: None,
            armament: None,
            sequence: String::new(),
            palette: None,
            is_player_palette: false,
            is_decoration: false,
            delay: 0,
            delay_relative_to: "Preparation".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithAttackOverlay {
    info: Rc<WithAttackOverlayInfo>,
    overlay: Rc<Animation>,
    attacking: Rc<Cell<bool>>,
    tick: Cell<i32>,
}

register_traits!(WithAttackOverlay: INotifyAttack, ITick);
info_impl!(WithAttackOverlayInfo => |info, init| {
    let self_ = init.self_.clone();
    let w = init.world();
    let rs = self_.trait_::<RenderSprites>();
    let body = self_.trait_or_default::<BodyOrientation>();
    let facing = self_.trait_or_default::<dyn IFacing>();
    let facing_func: Rc<dyn Fn() -> WAngle> = match (facing, body) {
        (None, _) => Rc::new(|| WAngle::ZERO),
        (Some(f), None) => Rc::new(move || f.facing()),
        (Some(f), Some(b)) => Rc::new(move || b.quantize_facing(f.facing())),
    };
    let overlay = Animation::new(w.map().sequences().clone(), &rs.get_image(&self_), Some(facing_func), None);
    overlay.is_decoration.set(info.is_decoration);
    let attacking = Rc::new(Cell::new(false));
    let (att, center) = (attacking.clone(), self_.clone());
    rs.add(
        AnimationWithOffset {
            animation: overlay.clone(),
            offset_func: None,
            disable_func: Some(Rc::new(move || !att.get())),
            zoffset_func: Some(Rc::new(move |p| z_offset_from_center(&center, p, 1))),
        },
        info.palette.clone(),
        info.is_player_palette,
    );
    Some(Rc::new(WithAttackOverlay { info, overlay, attacking, tick: Cell::new(0) }))
});

impl WithAttackOverlay {
    fn play_overlay(&self, self_: &ActorRef) {
        self.attacking.set(true);
        self.overlay.play_then_saved(
            &self.info.sequence,
            Rc::new(OverlayDone::Attack(crate::util::trait_rc(self_, self))),
        );
    }

    fn notify(&self, self_: &ActorRef, a: &Armament, relative_to: &str) {
        if self.info.delay_relative_to != relative_to || self.info.armament.as_deref().is_some_and(|n| !n.is_empty() && n != a.info.name) {
            return;
        }
        if self.info.delay > 0 {
            self.tick.set(self.info.delay);
        } else {
            self.play_overlay(self_);
        }
    }
}

impl INotifyAttack for WithAttackOverlay {
    fn attacking(&self, self_: &ActorRef, _target: &Target, a: &Armament, _barrel: &Barrel) {
        self.notify(self_, a, "Attack");
    }

    fn preparing_attack(&self, self_: &ActorRef, _target: &Target, a: &Armament, _barrel: &Barrel) {
        self.notify(self_, a, "Preparation");
    }
}

impl ITick for WithAttackOverlay {
    fn tick(&self, self_: &ActorRef) {
        if self.info.delay > 0 {
            self.tick.set(self.tick.get() - 1);
            if self.tick.get() == 0 {
                self.play_overlay(self_);
            }
        }
    }
}

/// `Traits/Render/WithSupportPowerActivationOverlay.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithSupportPowerActivationOverlayInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub sequence: String,
    pub offset: WVec,
    pub palette: Option<String>,
    pub is_player_palette: bool,
}

impl Default for WithSupportPowerActivationOverlayInfo {
    fn default() -> Self {
        WithSupportPowerActivationOverlayInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            sequence: "active".into(),
            offset: WVec::ZERO,
            palette: None,
            is_player_palette: false,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithSupportPowerActivationOverlay {
    state: ConditionalState,
    overlay: Rc<Animation>,
    visible: Rc<Cell<bool>>,
}

register_traits!(WithSupportPowerActivationOverlay: INotifySupportPower, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithSupportPowerActivationOverlayInfo => |info, init| {
    let self_ = init.self_.clone();
    let w = init.world();
    let rs = self_.trait_::<RenderSprites>();
    let body = self_.trait_::<BodyOrientation>();
    let overlay = Animation::new(w.map().sequences().clone(), &rs.get_image(&self_), None, None);
    let visible = Rc::new(Cell::new(false));
    let t = Rc::new(WithSupportPowerActivationOverlay { state: ConditionalState::new(&info.base), overlay, visible });
    t.overlay.play_then_saved(&info.sequence, Rc::new(OverlayDone::Activation(t.clone())));
    let (b, a, off, weak) = (body, self_.clone(), info.offset, Rc::downgrade(&t));
    let center = self_.clone();
    rs.add(
        AnimationWithOffset {
            animation: t.overlay.clone(),
            offset_func: Some(Rc::new(move || b.local_to_world(off.rotate(&b.quantize_orientation(a.orientation()))))),
            disable_func: Some(Rc::new(move || weak.upgrade().is_none_or(|t| t.state.is_trait_disabled() || !t.visible.get()))),
            zoffset_func: Some(Rc::new(move |p| z_offset_from_center(&center, p, 1))),
        },
        info.palette.clone(),
        info.is_player_palette,
    );
    Some(t)
});
conditional_simple!(WithSupportPowerActivationOverlay);

impl INotifySupportPower for WithSupportPowerActivationOverlay {
    fn charged(&self, _self_: &ActorRef) {}

    fn activated(&self, _self_: &ActorRef) {
        self.visible.set(true);
        if let Some(name) = self.overlay.current_sequence().map(|s| s.name.clone()) {
            self.overlay
                .play_then_saved(&name, Rc::new(OverlayDone::Activation(crate::util::trait_rc(_self_, self))));
        }
    }
}

/// `Traits/Render/WithDeliveryAnimation.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithDeliveryAnimationInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub active_sequence: String,
    pub body: String,
}

impl Default for WithDeliveryAnimationInfo {
    fn default() -> Self {
        WithDeliveryAnimationInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            active_sequence: "active".into(),
            body: "body".into(),
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithDeliveryAnimation {
    info: Rc<WithDeliveryAnimationInfo>,
    wsb: Rc<WithSpriteBody>,
    state: ConditionalState,
}

register_traits!(WithDeliveryAnimation: INotifyDelivery, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithDeliveryAnimationInfo => |info, init| Some(Rc::new(WithDeliveryAnimation {
    wsb: body_named(&init.self_, &info.body),
    state: ConditionalState::new(&info.base),
    info,
})));
conditional_plumbing!(WithDeliveryAnimation);

impl ConditionalHooks for WithDeliveryAnimation {
    fn conditional(&self) -> &ConditionalState {
        &self.state
    }

    fn trait_disabled(&self, self_: &ActorRef) {
        self.wsb.cancel_custom_animation(self_);
    }
}

impl INotifyCreated for WithDeliveryAnimation {
    fn created(&self, self_: &ActorRef) {
        conditional_created(self, self_);
    }
}

impl INotifyDelivery for WithDeliveryAnimation {
    fn incoming_delivery(&self, self_: &ActorRef) {
        if !self.state.is_trait_disabled() {
            self.wsb.play_custom_animation_repeating(self_, &self.info.active_sequence);
        }
    }

    fn delivered(&self, self_: &ActorRef) {
        if !self.state.is_trait_disabled() {
            self.wsb.cancel_custom_animation(self_);
        }
    }
}

/// `Traits/Render/WithResourceLevelOverlay.cs`.
#[derive(Clone, Debug, FieldLoad)]
pub struct WithResourceLevelOverlayInfo {
    #[field(ignore)]
    pub instance_name: Option<String>,
    #[field(flatten)]
    pub base: ConditionalTraitInfo,
    pub sequence: String,
    pub palette: Option<String>,
    pub is_player_palette: bool,
}

impl Default for WithResourceLevelOverlayInfo {
    fn default() -> Self {
        WithResourceLevelOverlayInfo {
            instance_name: None,
            base: ConditionalTraitInfo::default(),
            sequence: "resources".into(),
            palette: None,
            is_player_palette: false,
        }
    }
}

#[derive(rustora_engine::persist::Persist)]
pub struct WithResourceLevelOverlay {
    info: Rc<WithResourceLevelOverlayInfo>,
    state: ConditionalState,
    pub(crate) overlay: Rc<Animation>,
    pub(crate) player_resources: Rc<RefCell<Rc<crate::player::PlayerResources>>>,
}

register_traits!(WithResourceLevelOverlay: INotifyOwnerChanged, INotifyDamageStateChanged, INotifyCreated, IObservesVariables, IDisabledTrait, ISync);
info_impl!(WithResourceLevelOverlayInfo => |info, init| {
    let self_ = init.self_.clone();
    let w = init.world();
    let rs = self_.trait_::<RenderSprites>();
    let player_resources = Rc::new(RefCell::new(self_.owner().player_actor().trait_::<crate::player::PlayerResources>()));
    let overlay = Animation::new(w.map().sequences().clone(), &rs.get_image(&self_), None, None);
    let t = Rc::new(WithResourceLevelOverlay { state: ConditionalState::new(&info.base), overlay, player_resources, info });
    t.overlay.play_fetch_index_saved(&t.info.sequence, Rc::new(crate::render::FrameIndex::ResourceOverlay(t.clone())));
    let weak = Rc::downgrade(&t);
    rs.add(
        AnimationWithOffset {
            animation: t.overlay.clone(),
            offset_func: None,
            disable_func: Some(Rc::new(move || weak.upgrade().is_none_or(|t| t.state.is_trait_disabled()))),
            zoffset_func: Some(Rc::new(|_| 1024)),
        },
        t.info.palette.clone(),
        t.info.is_player_palette,
    );
    Some(t)
});
conditional_simple!(WithResourceLevelOverlay);

impl INotifyDamageStateChanged for WithResourceLevelOverlay {
    fn damage_state_changed(&self, self_: &ActorRef, _e: &AttackInfo) {
        if self.overlay.current_sequence().is_some() {
            let body = self_.trait_::<WithSpriteBody>();
            self.overlay.replace_anim(&body.normalize_sequence(self_, &self.info.sequence));
        }
    }
}

impl INotifyOwnerChanged for WithResourceLevelOverlay {
    fn on_owner_changed(&self, _self_: &ActorRef, _old: &rustora_engine::player::PlayerRef, new_owner: &rustora_engine::player::PlayerRef) {
        *self.player_resources.borrow_mut() = new_owner.player_actor().trait_::<crate::player::PlayerResources>();
    }
}

/// After an animation: repeats `sequence` on the body if it has it.
#[derive(rustora_engine::persist::Persist)]
#[persist(value)]
pub struct PlayIfHasSequence {
    body: Rc<crate::render::WithSpriteBody>,
    actor: ActorRef,
    sequence: String,
}

impl rustora_engine::persist::SavedFn for PlayIfHasSequence {
    fn call(&self) {
        if self.body.default_animation.has_sequence(&self.sequence) {
            self.body.play_custom_animation_repeating(&self.actor, &self.sequence);
        }
    }
}

/// Hides an overlay after its animation. It refers to the trait, not to its flag, because the animation may be
/// loaded before the trait that owns the flag.
#[derive(rustora_engine::persist::Persist)]
#[persist(value)]
pub enum OverlayDone {
    Muzzle(Rc<WithMuzzleOverlay>, usize),
    Parachute(Rc<WithParachute>),
    Attack(Rc<WithAttackOverlay>),
    Activation(Rc<WithSupportPowerActivationOverlay>),
    Smoke(Rc<WithDamageOverlay>),
}

impl rustora_engine::persist::SavedFn for OverlayDone {
    fn call(&self) {
        match self {
            OverlayDone::Muzzle(t, i) => {
                if let Some(f) = t.flashes.get().and_then(|f| f.get(*i)) {
                    f.visible.set(false);
                }
            }
            OverlayDone::Parachute(t) => t.render_prolonged.set(false),
            OverlayDone::Attack(t) => t.attacking.set(false),
            OverlayDone::Activation(t) => t.visible.set(false),
            OverlayDone::Smoke(t) => t.is_smoking.set(false),
        }
    }
}

/// The idle, loop and end sequences of `WithDamageOverlay`.
#[derive(rustora_engine::persist::Persist)]
#[persist(value)]
pub struct SmokeStage {
    overlay: Rc<WithDamageOverlay>,
    stage: u8,
}

impl rustora_engine::persist::SavedFn for SmokeStage {
    fn call(&self) {
        let o = &self.overlay;
        if self.stage == 0 {
            o.anim.play_then_saved(
                &o.info.loop_sequence,
                Rc::new(SmokeStage {
                    overlay: o.clone(),
                    stage: 1,
                }),
            );
        } else {
            o.anim.play_then_saved(&o.info.end_sequence, Rc::new(OverlayDone::Smoke(o.clone())));
        }
    }
}

/// After the opening sequence of a parachute.
#[derive(rustora_engine::persist::Persist)]
#[persist(value)]
pub struct ParachuteOpened(Rc<WithParachute>);

impl rustora_engine::persist::SavedFn for ParachuteOpened {
    fn call(&self) {
        if let Some(a) = &self.0.overlay {
            a.play_repeating(self.0.info.sequence.as_deref().unwrap_or_default());
        }
    }
}

/// Registers the save game loaders of this module.
pub(crate) fn register_persist() {
    rustora_engine::persist_values!(dyn rustora_engine::persist::SavedFn: PlayIfHasSequence, OverlayDone, SmokeStage, ParachuteOpened);
}
