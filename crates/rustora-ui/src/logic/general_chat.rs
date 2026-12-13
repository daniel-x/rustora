// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The general chat of rustora: an IRC channel on Libera.Chat, shown beside the server list and the multiplayer
//! lobby. It is connected while one of them is open and disconnected otherwise, also while playing. The same
//! connection collects the games that servers advertise in `irc::SERVERS_CHANNEL` for the server list.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use rustora_client::irc_games::IrcGames;
use rustora_net::irc::{self, IrcClient, IrcConfig, IrcEvent};
use rustora_net::irc_games::{self, now_millis};

use crate::draw::Rect;
use crate::logic::services;
use crate::net::{JoinTarget, SYSTEM_CLIENT_ID, TextNotification, TextNotificationPool, local_time};
use crate::widget::{ChromeLogic, KeyCallback, Ui, WidgetArgs, WidgetId};
use crate::widgets::TextFieldWidget;

/// The distance of the server list and the lobby from the upper left corner, and of the chat from the window
/// edges.
const MARGIN: i32 = 10;
/// The width of the server list and the lobby.
const DIALOG_WIDTH: i32 = 900;
const DIALOG_HEIGHT: i32 = 600;
/// Below the logo and the version label of the main menu.
const CHAT_Y: i32 = 306;
const MIN_CHAT_WIDTH: i32 = 280;
const MIN_CHAT_HEIGHT: i32 = 120;
const HISTORY_LENGTH: usize = 500;
/// Milliseconds before a lost connection is tried again.
const RETRY_DELAY: i64 = 30_000;

/// The connection and the lines of the general chat, kept across the menus that show it.
#[derive(Default)]
pub struct GeneralChat {
    irc: Option<IrcClient>,
    /// The own nick once the channel is joined.
    nick: Option<String>,
    retry_at: i64,
    lines: VecDeque<TextNotification>,
    /// The count of lines ever added, including the ones dropped from `lines`.
    total: usize,
    /// The nicks in the channel, sorted.
    users: Vec<String>,
    /// Grows with every change of `users`.
    users_revision: u64,
    /// The games advertised in the servers channel.
    pub games: IrcGames,
}

impl GeneralChat {
    fn push(&mut self, prefix: Option<String>, text: String, pool: TextNotificationPool) {
        if self.lines.len() == HISTORY_LENGTH {
            self.lines.pop_front();
        }
        self.lines.push_back(TextNotification {
            pool,
            client_id: SYSTEM_CLIENT_ID,
            prefix,
            text,
            prefix_color: None,
            text_color: None,
            time: local_time(),
        });
        self.total += 1;
    }

    fn connect(&mut self, name: &str) {
        self.irc = Some(IrcClient::connect(IrcConfig::player(name, &[irc::CHANNEL, irc::SERVERS_CHANNEL])));
        self.push(
            None,
            format!("Connecting to {} on Libera.Chat.", irc::CHANNEL),
            TextNotificationPool::System,
        );
    }

    fn set_users(&mut self, users: Vec<String>) {
        self.users = users;
        self.users_revision += 1;
    }

    fn disconnect(&mut self) {
        if self.irc.take().is_some() {
            self.nick = None;
            self.set_users(Vec::new());
            self.games.clear();
            self.retry_at = 0;
            self.push(None, "Disconnected.".into(), TextNotificationPool::System);
        }
    }

    fn poll(&mut self, now: i64) {
        let events = self.irc.as_ref().map(IrcClient::poll).unwrap_or_default();
        for event in events {
            match event {
                IrcEvent::Joined { channel, nick } if channel == irc::CHANNEL => {
                    self.push(None, format!("Joined as {nick}."), TextNotificationPool::System);
                    self.nick = Some(nick);
                }
                IrcEvent::Joined { channel, .. } => self.query_games(&channel),
                IrcEvent::Message { channel, nick, host, text } if channel.as_deref() == Some(irc::SERVERS_CHANNEL) => {
                    self.games.apply_message(&nick, &host, &text, now_millis());
                }
                IrcEvent::Message { channel, nick, text, .. } => {
                    let name = irc::display_name(&nick);
                    let prefix = if channel.is_none() {
                        format!("{name} (private)")
                    } else {
                        name.to_string()
                    };
                    self.push(Some(prefix), text, TextNotificationPool::Chat);
                }
                IrcEvent::Users { channel, users } if channel == irc::CHANNEL => self.set_users(users),
                IrcEvent::Users { users, .. } => self.games.retain_users(&users),
                IrcEvent::Disconnected(reason) => {
                    self.irc = None;
                    self.nick = None;
                    self.set_users(Vec::new());
                    self.games.clear();
                    self.retry_at = now + RETRY_DELAY;
                    self.push(None, format!("Disconnected: {reason}"), TextNotificationPool::System);
                }
            }
        }
        self.games.expire(now_millis());
    }

    /// Asks the servers in `channel` to advertise their games again.
    fn query_games(&self, channel: &str) {
        if let Some(irc) = &self.irc {
            irc.send(channel, &irc_games::query(now_millis()));
        }
    }

    /// Asks the servers to advertise their games again, for a refresh of the server list.
    pub fn refresh_games(&self) {
        self.query_games(irc::SERVERS_CHANNEL);
    }

    fn send(&mut self, text: &str) -> bool {
        let (Some(irc), Some(nick)) = (&self.irc, &self.nick) else {
            return false;
        };
        irc.send(irc::CHANNEL, text);
        let name = irc::display_name(nick).to_string();
        self.push(Some(name), text.to_string(), TextNotificationPool::Chat);
        true
    }
}

/// Places the server list or the lobby as close to the center as the general chat allows: centered, then moved
/// left of the chat, or above it when the chat is below the dialogs.
pub fn place_dialog(ui: &mut Ui, window: WidgetId) {
    let (window_width, window_height) = ui.resolution;
    let chat = chat_rect(ui.resolution);
    let bounds = &mut ui.node_mut(window).bounds;
    bounds.x = (window_width - bounds.w) / 2;
    bounds.y = (window_height - bounds.h) / 2;
    if chat.y > CHAT_Y {
        bounds.y = bounds.y.min(chat.y - MARGIN - bounds.h).max(MARGIN);
    } else {
        bounds.x = bounds.x.min(chat.x - MARGIN - bounds.w).max(MARGIN);
    }
}

/// The place of the general chat: the right half of the room right of the dialogs, from below the logo down, or
/// the right half below the dialogs when the window is too narrow for that. It is at least `MIN_CHAT_WIDTH` wide
/// where the room allows.
fn chat_rect((window_width, window_height): (i32, i32)) -> Rect {
    let right_room = window_width - (MARGIN + DIALOG_WIDTH + MARGIN) - MARGIN;
    let below_y = MARGIN + DIALOG_HEIGHT + MARGIN;
    let half = |room: i32| (room / 2).max(MIN_CHAT_WIDTH).min(room);
    let (width, y) = if right_room >= MIN_CHAT_WIDTH {
        (half(right_room), CHAT_Y)
    } else if window_height - below_y - MARGIN >= MIN_CHAT_HEIGHT {
        (half(window_width - 2 * MARGIN), below_y)
    } else {
        (MIN_CHAT_WIDTH, CHAT_Y)
    };
    Rect::new(window_width - width - MARGIN, y, width, window_height - y - MARGIN)
}

/// The arguments that `GENERAL_CHAT` is loaded with: the place of the chat.
pub fn widget_args(ui: &Ui) -> WidgetArgs {
    let chat = chat_rect(ui.resolution);
    let mut args = WidgetArgs::default();
    args.substitutions.insert("CHAT_X".into(), chat.x);
    args.substitutions.insert("CHAT_Y".into(), chat.y);
    args.substitutions.insert("CHAT_WIDTH".into(), chat.w);
    args.substitutions.insert("CHAT_HEIGHT".into(), chat.h);
    args
}

/// Whether the server list, a multiplayer lobby, or the connecting or connection failed dialog of a multiplayer
/// server is open, also below other windows. The dialogs count on their own, because the lobby is gone when a
/// player is kicked or the connection is lost.
fn multiplayer_menu_open(ui: &Ui) -> bool {
    let multiplayer = services(ui).net.borrow().target != JoinTarget::SinglePlayer;
    ui.windows().iter().any(|&w| match ui.node(w).id.as_deref() {
        Some("MULTIPLAYER_PANEL") => true,
        Some("SERVER_LOBBY" | "CONNECTING_PANEL" | "CONNECTIONFAILED_PANEL") => multiplayer,
        _ => false,
    })
}

struct GeneralChatLogic {
    panel: WidgetId,
    title: WidgetId,
    display: WidgetId,
    user_list: WidgetId,
    templates: [(TextNotificationPool, WidgetId); 2],
    user_template: WidgetId,
    seen: usize,
    /// The `users_revision` that the user list shows.
    users_shown: Option<u64>,
    /// The window size that the chat and the dialogs beside it are laid out for.
    resolution: (i32, i32),
}

impl GeneralChatLogic {
    /// Fills the user list with the names of the users, without the nick prefixes.
    fn show_users(&self, ui: &mut Ui, users: &[String]) {
        ui.remove_children(self.user_list);
        let scrollbar = ui.get::<crate::widgets::ScrollPanelWidget>(self.user_list).scrollbar_width;
        let template_x = ui.node(self.user_template).bounds.x;
        let width = ui.node(self.user_list).bounds.w - scrollbar - template_x;
        let font = ui.label(self.user_template).font.clone();
        for nick in users {
            let row = ui.clone_widget(self.user_template);
            ui.node_mut(row).bounds.w = width;
            let name = ui.truncate_text(&font, irc::display_name(nick), width);
            ui.label(row).get_text = Some(Rc::new(move || name.clone()));
            ui.add_child(self.user_list, row);
        }
    }

    fn add_line(&self, ui: &mut Ui, line: &TextNotification) {
        let Some(&(_, template)) = self.templates.iter().find(|(pool, _)| *pool == line.pool) else {
            return;
        };
        let widget = ui.clone_widget(template);
        let width = ui.node(self.display).bounds.w - ui.get::<crate::widgets::ScrollPanelWidget>(self.display).scrollbar_width;
        crate::logic::lobby::setup_text_notification(ui, widget, line, width, true);
        let at_bottom = ui.scrolled_to_bottom(self.display);
        ui.add_child(self.display, widget);
        if at_bottom {
            ui.scroll_to_bottom(self.display, true);
        }
    }

    /// Lays out the chat, the server list and the multiplayer lobby for the current window size, and fills the chat
    /// display and the user list again for their new widths.
    fn relayout(&mut self, ui: &mut Ui) {
        self.resolution = ui.resolution;
        ui.node_mut(self.panel).bounds = chat_rect(ui.resolution);
        ui.relayout_children(self.panel);
        show_title(ui, self.title);
        let multiplayer = services(ui).net.borrow().target != JoinTarget::SinglePlayer;
        for window in ui.windows().to_vec() {
            let beside_chat = match ui.node(window).id.as_deref() {
                Some("MULTIPLAYER_PANEL") => true,
                Some("SERVER_LOBBY") => multiplayer,
                _ => false,
            };
            if beside_chat {
                place_dialog(ui, window);
                ui.relayout_children(window);
            }
        }
        ui.remove_children(self.display);
        let services = services(ui);
        let (history, total) = {
            let chat = services.general_chat.borrow();
            (chat.lines.iter().cloned().collect::<Vec<_>>(), chat.total)
        };
        for line in &history {
            self.add_line(ui, line);
        }
        self.seen = total;
        self.users_shown = None;
    }

    /// Whether the top window leaves the chat uncovered. The server list and the lobby do not count: they may
    /// overlap the chat in small windows.
    fn uncovered(&self, ui: &Ui) -> bool {
        let chat = ui.render_bounds(self.panel);
        ui.current_window().is_none_or(|w| {
            matches!(ui.node(w).id.as_deref(), Some("MULTIPLAYER_PANEL" | "SERVER_LOBBY")) || !ui.render_bounds(w).intersects(chat)
        })
    }
}

impl ChromeLogic for GeneralChatLogic {
    fn tick(&mut self, ui: &mut Ui) {
        if ui.resolution != self.resolution {
            self.relayout(ui);
        }
        let services = services(ui);
        let wanted = multiplayer_menu_open(ui);
        let now = ui.run_time();
        let new_lines = {
            let mut chat = services.general_chat.borrow_mut();
            if !wanted {
                chat.disconnect();
            } else if chat.irc.is_none() && now >= chat.retry_at {
                let name = services.settings.borrow().player.name.clone();
                chat.connect(&name);
            }
            chat.poll(now);
            let skip = (chat.lines.len() + self.seen).saturating_sub(chat.total);
            let lines: Vec<_> = chat.lines.iter().skip(skip).cloned().collect();
            self.seen = chat.total;
            lines
        };
        for line in &new_lines {
            self.add_line(ui, line);
        }
        let users = {
            let chat = services.general_chat.borrow();
            (self.users_shown != Some(chat.users_revision)).then(|| (chat.users_revision, chat.users.clone()))
        };
        if let Some((revision, users)) = users {
            self.show_users(ui, &users);
            self.users_shown = Some(revision);
        }
        let visible = wanted && self.uncovered(ui);
        ui.node_mut(self.panel).visible = visible;
    }

    fn disposed(&mut self, ui: &mut Ui) {
        services(ui).general_chat.borrow_mut().disconnect();
        for (_, template) in self.templates {
            ui.dispose_detached(template);
        }
        ui.dispose_detached(self.user_template);
    }
}

/// Shows the title of the chat in the label `title`, truncated to its width.
fn show_title(ui: &mut Ui, title: WidgetId) {
    let font = ui.label(title).font.clone();
    let text = ui.truncate_text(&font, &format!("General Chat - {}", irc::CHANNEL), ui.node(title).bounds.w);
    ui.label(title).get_text = Some(Rc::new(move || text.clone()));
}

/// `GeneralChatLogic`'s constructor.
pub fn create(ui: &mut Ui, widget: WidgetId) -> Rc<RefCell<dyn ChromeLogic>> {
    let panel = ui.child(widget, "GENERAL_CHAT_PANEL");
    ui.node_mut(panel).visible = false;
    let title = ui.child(panel, "TITLE");
    show_title(ui, title);
    let display = ui.child(panel, "CHAT_DISPLAY");
    ui.remove_children(display);
    let user_list = ui.child(panel, "USER_LIST");
    ui.remove_children(user_list);
    let user_template = ui.load_widget("GENERAL_CHAT_USER", None, &WidgetArgs::default());
    let templates = [
        (
            TextNotificationPool::Chat,
            ui.load_widget("CHAT_LINE_TEMPLATE", None, &WidgetArgs::default()),
        ),
        (
            TextNotificationPool::System,
            ui.load_widget("SYSTEM_LINE_TEMPLATE", None, &WidgetArgs::default()),
        ),
    ];
    let text_field = ui.child(panel, "CHAT_TEXTFIELD");
    {
        let mut field = ui.get::<TextFieldWidget>(text_field);
        let on_enter: KeyCallback = Rc::new(move |ui, _| {
            let text = ui.get::<TextFieldWidget>(text_field).text();
            if !text.is_empty() && services(ui).general_chat.borrow_mut().send(&text) {
                ui.scroll_to_bottom(display, false);
                ui.get::<TextFieldWidget>(text_field).set_text("");
            }
            true
        });
        field.on_enter_key = Some(on_enter);
        field.on_esc_key = Some(Rc::new(move |ui, _| ui.yield_keyboard_focus(text_field)));
    }
    let logic = GeneralChatLogic {
        panel,
        title,
        display,
        user_list,
        templates,
        user_template,
        seen: 0,
        users_shown: None,
        resolution: ui.resolution,
    };
    let history: Vec<_> = services(ui).general_chat.borrow().lines.iter().cloned().collect();
    for line in &history {
        logic.add_line(ui, line);
    }
    let seen = services(ui).general_chat.borrow().total;
    Rc::new(RefCell::new(GeneralChatLogic { seen, ..logic }))
}
