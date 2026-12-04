// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Ports of `LocalProfileLogic.cs` and `LoadLocalPlayerProfileLogic.cs`: the panel of the main menu that creates
//! the player's key, explains how to link it to a forum account, and shows the linked profile.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use rustora_client::local_profile::{LinkState, LocalPlayerProfile};

use super::{NoLogic, services};
use crate::loader::cell;
use crate::widget::{ChromeLogic, Ui, WidgetArgs, WidgetId};

/// `LoadLocalPlayerProfileLogic`.
pub fn load(ui: &mut Ui, widget: WidgetId) -> Rc<RefCell<dyn ChromeLogic>> {
    ui.load_widget("LOCAL_PROFILE_PANEL", Some(widget), &WidgetArgs::default());
    cell(NoLogic)
}

/// `LocalProfileLogic`. `minimalProfile` of C# follows whether a window is open; [`ChromeLogic::tick`] updates it.
struct LocalProfileLogic {
    widget: WidgetId,
    profile: Arc<LocalPlayerProfile>,
    minimal: Rc<Cell<bool>>,
    not_found: Rc<Cell<bool>>,
    badges_visible: Rc<Cell<bool>>,
    /// A profile request runs; its value is `updateNotFound` of `RefreshComplete`.
    pending_refresh: Rc<Cell<Option<bool>>>,
    last_state: LinkState,
}

fn refresh(profile: &LocalPlayerProfile, pending: &Cell<Option<bool>>, update_not_found: bool) {
    if profile.refresh_player_data() {
        pending.set(Some(update_not_found));
    }
}

/// Shows a child of `widget` while `f` is true for the link state and no window is open.
fn show_in_state(
    ui: &mut Ui,
    widget: WidgetId,
    name: &str,
    profile: &Arc<LocalPlayerProfile>,
    minimal: &Rc<Cell<bool>>,
    f: impl Fn(LinkState) -> bool + 'static,
) {
    let id = ui.child(widget, name);
    let (profile, minimal) = (profile.clone(), minimal.clone());
    ui.set_visible_fn(id, move || f(profile.state()) && !minimal.get());
}

fn on_click(ui: &Ui, widget: WidgetId, name: &str, action: impl Fn(&mut Ui) + 'static) {
    let id = ui.child(widget, name);
    ui.button(id).on_click = Some(Rc::new(action));
}

pub fn create(ui: &mut Ui, widget: WidgetId) -> Rc<RefCell<dyn ChromeLogic>> {
    let profile = services(ui).local_profile.clone();
    let minimal = Rc::new(Cell::new(ui.current_window().is_some()));
    let not_found = Rc::new(Cell::new(false));
    let badges_visible = Rc::new(Cell::new(false));
    let pending_refresh: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));

    show_in_state(ui, widget, "GENERATE_KEYS", &profile, &minimal, |s| s == LinkState::Uninitialized);
    show_in_state(ui, widget, "GENERATING_KEYS", &profile, &minimal, |s| {
        s == LinkState::GeneratingKeys
    });
    let nf = not_found.clone();
    show_in_state(ui, widget, "REGISTER_FINGERPRINT", &profile, &minimal, move |s| {
        s == LinkState::Unlinked && !nf.get()
    });
    show_in_state(ui, widget, "CHECKING_FINGERPRINT", &profile, &minimal, |s| {
        s == LinkState::CheckingLink
    });
    let nf = not_found.clone();
    show_in_state(ui, widget, "FINGERPRINT_NOT_FOUND", &profile, &minimal, move |s| {
        s == LinkState::Unlinked && nf.get()
    });
    show_in_state(ui, widget, "CONNECTION_ERROR", &profile, &minimal, |s| {
        s == LinkState::ConnectionFailed
    });

    let p = profile.clone();
    on_click(ui, widget, "GENERATE_KEY", move |_| p.generate_keypair());
    let (p, pending) = (profile.clone(), pending_refresh.clone());
    on_click(ui, widget, "CHECK_KEY", move |_| refresh(&p, &pending, true));
    let p = profile.clone();
    on_click(ui, widget, "DELETE_KEY", move |ui| {
        p.delete_keypair();
        ui.run_after_tick(Ui::reset_tooltips);
    });
    let nf = not_found.clone();
    on_click(ui, widget, "FINGERPRINT_NOT_FOUND_CONTINUE", move |ui| {
        nf.set(false);
        ui.run_after_tick(Ui::reset_tooltips);
    });
    let (p, pending) = (profile.clone(), pending_refresh.clone());
    on_click(ui, widget, "CONNECTION_ERROR_RETRY", move |_| refresh(&p, &pending, true));

    let header = ui.child(widget, "PROFILE_HEADER");
    let p = profile.clone();
    ui.set_visible_fn(header, move || p.state() == LinkState::Linked);
    for (name, field) in [("PROFILE_NAME", false), ("PROFILE_RANK", true)] {
        let label = ui.child(widget, name);
        let p = profile.clone();
        ui.label(label).get_text = Some(Rc::new(move || {
            p.profile_data()
                .map(|d| if field { d.profile_rank } else { d.profile_name })
                .unwrap_or_default()
        }));
    }
    let destroy_key = ui.child(widget, "DESTROY_KEY");
    let p = profile.clone();
    ui.button(destroy_key).on_click = Some(Rc::new(move |_| p.delete_keypair()));
    let m = minimal.clone();
    ui.button(destroy_key).is_disabled = Some(Rc::new(move || m.get()));

    let badge_container = ui.child(widget, "BADGES_CONTAINER");
    let (bv, m, p) = (badges_visible.clone(), minimal.clone(), profile.clone());
    ui.set_visible_fn(badge_container, move || bv.get() && !m.get() && p.state() == LinkState::Linked);

    refresh(&profile, &pending_refresh, false);
    cell(LocalProfileLogic {
        widget,
        profile,
        minimal,
        not_found,
        badges_visible,
        pending_refresh,
        last_state: LinkState::CheckingLink,
    })
}

impl LocalProfileLogic {
    /// `RefreshComplete`.
    fn refresh_complete(&self, ui: &mut Ui, update_not_found: bool) {
        let state = self.profile.state();
        if update_not_found {
            self.not_found.set(state == LinkState::Unlinked);
        }
        self.badges_visible.set(false);
        let data = self.profile.profile_data().filter(|d| !d.badges.is_empty());
        if let Some(data) = data.filter(|_| state == LinkState::Linked) {
            let header_width = ui.node(ui.child(self.widget, "PROFILE_HEADER")).bounds.w;
            let negotiate_width: Rc<dyn Fn(i32) -> i32> = Rc::new(move |_| header_width);
            let container = ui.child(self.widget, "BADGES_CONTAINER");
            ui.remove_children(container);
            let args = WidgetArgs::default()
                .with_value("profile", data)
                .with_value("negotiateWidth", negotiate_width);
            let badges = ui.load_widget("PLAYER_PROFILE_BADGES_INSERT", Some(container), &args);
            let height = ui.node(badges).bounds.h;
            if height > 0 {
                ui.node_mut(container).bounds.h = height;
                self.badges_visible.set(true);
            }
        }
        ui.reset_tooltips();
    }
}

impl ChromeLogic for LocalProfileLogic {
    fn tick(&mut self, ui: &mut Ui) {
        self.minimal.set(ui.current_window().is_some());
        let state = self.profile.state();
        if state != self.last_state
            && state == LinkState::Unlinked
            && let Some(key) = self.profile.public_key()
        {
            ui.clipboard.set(&key);
        }
        self.last_state = state;
        if state != LinkState::CheckingLink
            && let Some(update_not_found) = self.pending_refresh.take()
        {
            self.refresh_complete(ui, update_not_found);
        }
    }
}
