// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Ports of `RegisteredProfileTooltipLogic.cs` and `PlayerProfileBadgesLogic.cs`. As a rustora addition, the tooltip
//! of a registered player also shows the location and the anonymized IP address, like the tooltip of an anonymous
//! player.

use std::cell::RefCell;
use std::rc::Rc;

use rustora_net::session::Client;

use super::{NoLogic, message};
use crate::loader::cell;
use crate::player_database::{self, PlayerProfile};
use crate::widget::{ChromeLogic, Ui, WidgetArgs, WidgetId};
use crate::widgets::BadgeWidget;

fn client(args: &WidgetArgs) -> Option<Client> {
    args.value::<Option<Client>>("client").flatten()
}

/// The text that a label shows.
fn label_text(ui: &Ui, label: WidgetId) -> String {
    let l = ui.label(label);
    match &l.get_text {
        Some(f) => f(),
        None => ui.assets.borrow().messages.get(l.text.as_deref().unwrap_or_default()),
    }
}

fn text_width(ui: &mut Ui, label: WidgetId, text: &str) -> i32 {
    let font = ui.label(label).font.clone();
    ui.measure(&font, text).0
}

fn set_text(ui: &mut Ui, label: WidgetId, text: String) {
    ui.label(label).get_text = Some(Rc::new(move || text.clone()));
}

/// `RegisteredProfileTooltipLogic`: shows a loading message until the profile download finishes. The location and the
/// address rows follow the header lines.
pub fn registered(ui: &mut Ui, widget: WidgetId, args: &WidgetArgs) -> Rc<RefCell<dyn ChromeLogic>> {
    let Some(client) = client(args) else {
        return cell(NoLogic);
    };
    let header = ui.child(widget, "HEADER");
    let badges = ui.child(widget, "BADGES_CONTAINER");
    let profile_header = ui.child(header, "PROFILE_HEADER");
    let message_header = ui.child(header, "MESSAGE_HEADER");
    let message_label = ui.child(message_header, "MESSAGE");
    let loaded = Rc::new(std::cell::Cell::new(false));
    let l = loaded.clone();
    ui.set_visible_fn(profile_header, move || l.get());
    let l = loaded.clone();
    ui.set_visible_fn(message_header, move || !l.get());
    let max_width = ui.node(widget).bounds.w;
    let mut tooltip = RegisteredTooltip {
        widget,
        header,
        badges,
        profile_header,
        message_header,
        message_label,
        client,
        loaded,
        done: false,
        max_width,
        address: None,
        address_width: 0,
    };
    let message_height = ui.node(message_header).bounds.h;
    ui.node_mut(header).bounds.h += message_height;
    tooltip.add_address(ui);
    tooltip.show_message(ui, "label-loading-player-profile");
    ui.node_mut(widget).bounds.h = ui.node(header).bounds.h;
    ui.node_mut(badges).visible = false;
    tooltip.poll(ui);
    cell(tooltip)
}

struct RegisteredTooltip {
    widget: WidgetId,
    header: WidgetId,
    badges: WidgetId,
    profile_header: WidgetId,
    message_header: WidgetId,
    message_label: WidgetId,
    client: Client,
    loaded: Rc<std::cell::Cell<bool>>,
    done: bool,
    max_width: i32,
    /// The rows with the location and the address, if the client has either.
    address: Option<WidgetId>,
    /// The width that the address rows need.
    address_width: i32,
}

impl RegisteredTooltip {
    /// Adds the rows with the location and the address right below the message, with its left margin.
    fn add_address(&mut self, ui: &mut Ui) {
        let location = crate::geoip::client_location(&self.client);
        if location.is_none() && self.client.anonymized_ip_address.is_none() {
            return;
        }
        let address = ui.load_widget("PLAYER_PROFILE_ADDRESS_INSERT", Some(self.header), &WidgetArgs::default());
        let margin = ui.node(self.message_label).bounds.x;
        ui.node_mut(address).bounds.y = ui.node(self.message_header).bounds.y + ui.node(self.message_label).bounds.bottom();
        let mut height = 0;
        let rows = [("LOCATION", location), ("IP", self.client.anonymized_ip_address.clone())];
        for (name, text) in rows {
            let label = ui.child(address, name);
            let Some(text) = text else {
                ui.node_mut(label).visible = false;
                continue;
            };
            let font = ui.label(label).font.clone();
            let text = ui.truncate_text(&font, &text, self.max_width - 2 * margin);
            self.address_width = self.address_width.max(text_width(ui, label, &text) + 2 * margin);
            set_text(ui, label, text);
            let bounds = &mut ui.node_mut(label).bounds;
            bounds.x = margin;
            bounds.y = height;
            height += bounds.h;
        }
        ui.node_mut(address).bounds.h = height;
        ui.node_mut(self.header).bounds.h += height;
        self.address = Some(address);
    }

    fn show_message(&self, ui: &mut Ui, key: &str) {
        let text = message(ui, key);
        let width = (text_width(ui, self.message_label, &text) + 2 * ui.node(self.message_label).bounds.x).max(self.address_width);
        set_text(ui, self.message_label, text);
        ui.node_mut(self.header).bounds.w = width;
        ui.node_mut(self.widget).bounds.w = width;
    }

    fn poll(&mut self, ui: &mut Ui) {
        if self.done {
            return;
        }
        let Some(result) = self.client.fingerprint.as_deref().and_then(player_database::profile) else {
            return;
        };
        self.done = true;
        match result {
            Some(profile) => self.show_profile(ui, &profile),
            None => self.show_message(ui, "label-loading-player-profile-failed"),
        }
    }

    fn show_profile(&self, ui: &mut Ui, profile: &PlayerProfile) {
        let name = ui.child(self.profile_header, "PROFILE_NAME");
        let rank = ui.child(self.profile_header, "PROFILE_RANK");
        let admin = ui.child(self.profile_header, "GAME_ADMIN");
        let admin_label = ui.child(admin, "LABEL");
        let header_offset = ui.node(self.profile_header).bounds.h - ui.node(self.message_header).bounds.h;
        set_text(ui, name, profile.profile_name.clone());
        set_text(ui, rank, profile.profile_rank.clone());
        let mut width = (text_width(ui, name, &profile.profile_name) + 2 * ui.node(name).bounds.x).max(self.address_width);
        width = width.max(text_width(ui, rank, &profile.profile_rank) + 2 * ui.node(rank).bounds.x);
        ui.node_mut(self.header).bounds.h += header_offset;
        let header_height = ui.node(self.header).bounds.h;
        ui.node_mut(self.badges).bounds.y += header_height;
        if self.client.is_admin {
            let text = label_text(ui, admin_label);
            width = width.max(text_width(ui, admin_label, &text) + 2 * ui.node(admin_label).bounds.x);
            ui.set_visible_fn(admin, || true);
            let admin_height = ui.node(admin_label).bounds.h;
            ui.node_mut(self.profile_header).bounds.h += admin_height;
            ui.node_mut(self.header).bounds.h += admin_height;
            ui.node_mut(self.badges).bounds.y += admin_height;
        }
        if let Some(address) = self.address {
            let last_line = if self.client.is_admin { admin } else { rank };
            ui.node_mut(address).bounds.y = ui.node(self.profile_header).bounds.y + ui.node(last_line).bounds.bottom();
        }
        let max_width = self.max_width;
        if !profile.badges.is_empty() {
            let shared = Rc::new(std::cell::Cell::new(width));
            let s = shared.clone();
            let negotiate_width: Rc<dyn Fn(i32) -> i32> = Rc::new(move |badge_width| {
                s.set(badge_width.max(s.get()).min(max_width));
                s.get()
            });
            let args = WidgetArgs::default()
                .with_value("profile", profile.clone())
                .with_value("negotiateWidth", negotiate_width);
            let inserted = ui.load_widget("PLAYER_PROFILE_BADGES_INSERT", Some(self.badges), &args);
            width = shared.get();
            let height = ui.node(inserted).bounds.h;
            if height > 0 {
                ui.node_mut(self.badges).bounds.h = height;
                ui.node_mut(self.badges).visible = true;
            }
        }
        width = width.min(max_width);
        ui.node_mut(self.header).bounds.w = width;
        ui.node_mut(self.widget).bounds.w = width;
        ui.node_mut(self.badges).bounds.w = width;
        let badges_height = if ui.node(self.badges).visible {
            ui.node(self.badges).bounds.h
        } else {
            0
        };
        ui.node_mut(self.widget).bounds.h = ui.node(self.header).bounds.h + badges_height;
        if let Some(separator) = ui.find(self.badges, "SEPARATOR") {
            let x = ui.node(separator).bounds.x;
            ui.node_mut(separator).bounds.w = width - 2 * x;
        }
        self.loaded.set(true);
    }
}

impl ChromeLogic for RegisteredTooltip {
    fn tick(&mut self, ui: &mut Ui) {
        self.poll(ui);
    }
}

/// `PlayerProfileBadgesLogic`.
pub fn badges(ui: &mut Ui, widget: WidgetId, args: &WidgetArgs) -> Rc<RefCell<dyn ChromeLogic>> {
    let Some(profile) = args.value::<PlayerProfile>("profile") else {
        return cell(NoLogic);
    };
    let negotiate_width = args
        .value::<Rc<dyn Fn(i32) -> i32>>("negotiateWidth")
        .unwrap_or_else(|| Rc::new(|w| w));
    let show = !profile.badges.is_empty();
    ui.set_visible_fn(widget, move || show);
    let template = ui.child(widget, "BADGE_TEMPLATE");
    ui.node_mut(widget).children.retain(|&c| c != template);
    let template_icon = ui.child(template, "ICON");
    let template_label = ui.child(template, "LABEL");
    let max_label_width = profile
        .badges
        .iter()
        .map(|b| text_width(ui, template_label, &b.label))
        .max()
        .unwrap_or(0);
    let icon_right = ui.node(template_icon).bounds.right();
    let width = negotiate_width(2 * ui.node(template_label).bounds.x - icon_right + max_label_width);
    ui.node_mut(widget).bounds.w = width;
    let template_bounds = ui.node(template).bounds;
    let mut offset = template_bounds.y + 3;
    for badge in &profile.badges {
        let b = ui.clone_widget(template);
        let icon = ui.child(b, "ICON");
        ui.get::<BadgeWidget>(icon).badge = Some(badge.clone());
        let label = ui.child(b, "LABEL");
        let font = ui.label(label).font.clone();
        let label_width = width - ui.node(label).bounds.x - ui.node(icon).bounds.x;
        let text = ui.truncate_text(&font, &badge.label, label_width);
        set_text(ui, label, text);
        ui.node_mut(b).bounds.y = offset;
        ui.add_child(widget, b);
        offset += template_bounds.h;
    }
    if offset > template_bounds.y {
        offset += 5;
    }
    ui.node_mut(widget).bounds.h = offset;
    ui.dispose_detached(template);
    cell(NoLogic)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use rustora_fs::ReadFs;
    use rustora_net::session::Client;

    use crate::assets::Assets;
    use crate::loader::WidgetLoader;
    use crate::player_database;
    use crate::widget::{Ui, WidgetArgs, WidgetId};

    struct Chrome(Vec<u8>);

    impl ReadFs for Chrome {
        fn try_open(&self, filename: &str) -> Option<Vec<u8>> {
            (filename == "tooltips.yaml").then(|| self.0.clone())
        }

        fn exists(&self, filename: &str) -> bool {
            filename == "tooltips.yaml"
        }
    }

    fn tooltip(game: &str, client: Client) -> (Ui, WidgetId) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/mods")
            .join(game)
            .join("chrome/tooltips.yaml");
        let fs: Rc<dyn ReadFs> = Rc::new(Chrome(std::fs::read(path).expect("tooltips.yaml")));
        let loader = WidgetLoader::new(&["tooltips.yaml".to_string()], &*fs).expect("layouts");
        let mut ui = Ui::new(
            Rc::new(RefCell::new(Assets::empty(fs))),
            Rc::new(loader),
            (800, 600),
            Rc::new(crate::logic::Services::default()),
        );
        let args = WidgetArgs::default().with_value("client", Some(client));
        let widget = ui.load_widget("REGISTERED_PLAYER_TOOLTIP", None, &args);
        (ui, widget)
    }

    fn registered(fingerprint: &str, is_admin: bool) -> Client {
        Client {
            fingerprint: Some(fingerprint.to_string()),
            location: Some("Germany".to_string()),
            anonymized_ip_address: Some("192.0.2.*".to_string()),
            is_admin,
            ..Client::default()
        }
    }

    /// The bottoms of the header lines, the tops and bottoms of the address rows and the header and tooltip heights.
    fn layout(ui: &Ui, widget: WidgetId) -> (i32, [i32; 2], i32, i32) {
        let header = ui.child(widget, "HEADER");
        let address = ui.child(header, "PLAYER_PROFILE_ADDRESS_INSERT");
        let ip = ui.child(address, "IP");
        let top = ui.node(address).bounds.y;
        (
            top,
            [top + ui.node(ip).bounds.y, top + ui.node(ip).bounds.bottom()],
            ui.node(header).bounds.h,
            ui.node(widget).bounds.h,
        )
    }

    #[test]
    fn a_registered_player_shows_the_address_below_the_header_lines() {
        player_database::set_profile("loading", None);
        player_database::set_profile("loaded", Some("Player:\n\tProfileName: someone\n\tProfileRank: Player\n"));
        let expected = [
            ("common", "loading", false, (23, [35, 47], 50, 50)),
            ("common", "loaded", false, (36, [48, 60], 67, 67)),
            ("common", "loaded", true, (48, [60, 72], 79, 79)),
            ("cnc", "loading", false, (24, [36, 48], 50, 50)),
            ("cnc", "loaded", true, (48, [60, 72], 78, 78)),
        ];
        for (game, fingerprint, is_admin, layout_of) in expected {
            let (ui, widget) = tooltip(game, registered(fingerprint, is_admin));
            assert_eq!(layout(&ui, widget), layout_of, "{game} {fingerprint} admin {is_admin}");
        }
    }

    #[test]
    fn a_registered_player_without_an_address_gets_no_rows() {
        player_database::set_profile("quiet", None);
        let client = Client {
            fingerprint: Some("quiet".to_string()),
            ..Client::default()
        };
        let (ui, widget) = tooltip("common", client);
        let header = ui.child(widget, "HEADER");
        assert!(ui.find(header, "PLAYER_PROFILE_ADDRESS_INSERT").is_none());
        assert_eq!(ui.node(widget).bounds.h, 26);
    }
}
