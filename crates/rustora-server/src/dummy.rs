// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora addition: the dummy player. With `ServerSettings::dummy_player`, a lobby without human players
//! shows the virtual player `Dummy` to the master server, so the game does not look empty. Dummy has no connection
//! and no place in the lobby state. The first human who joins sees Dummy say `hf!` and leave.

use rustora_core::fieldloader::Color;
use rustora_game::players::sync_client_to_player_reference;
use rustora_net::order::RawOrder;
use rustora_net::session::{Client, Session};

use crate::server::{FluentArg, Server, ServerState, create_frame};

pub const DUMMY_NAME: &str = "Dummy";
const DUMMY_GREETING: &str = "hf!";
const DUMMY_COLOR: Color = Color::from_argb(0xff, 0x80, 0x80, 0x80);

impl Server {
    /// Whether Dummy is in the game: the feature is on and no human is in the lobby.
    pub(crate) fn dummy_present(&self) -> bool {
        self.settings.dummy_player && self.state == ServerState::WaitingPlayers && self.lobby.non_bot_clients().next().is_none()
    }

    /// Dummy as a client with the index `index` in the first free slot of `lobby`, or as a spectator.
    pub(crate) fn dummy_client(&self, index: i32, lobby: &Session) -> Client {
        let mut client = Client {
            index,
            name: Some(DUMMY_NAME.to_string()),
            faction: Some("Random".to_string()),
            color: DUMMY_COLOR,
            preferred_color: DUMMY_COLOR,
            slot: lobby.first_empty_slot(),
            ..Default::default()
        };
        if let Some(pr) = client.slot.as_ref().and_then(|s| self.map.players.get(s)) {
            sync_client_to_player_reference(&mut client, pr);
        }
        client
    }

    /// Shows the client `player_index` that Dummy was in the lobby, said `hf!` and left.
    pub(crate) fn dummy_greet(&mut self, player_index: i32) {
        let index = self.choose_free_player_index();
        let mut lobby = self.lobby.clone();
        lobby.clients.push(self.dummy_client(index, &self.lobby));
        self.send_order_to(player_index, "SyncLobbyClients", &lobby.serialize_clients());
        let chat = RawOrder::from_target_string("Chat", DUMMY_GREETING, true).serialize();
        self.dispatch_frame_to_client(player_index, create_frame(index, 0, &chat));
        let player = ("player", FluentArg::from(DUMMY_NAME));
        self.send_fluent_message_to(player_index, "notification-lobby-disconnected", &[player]);
        let clients = self.lobby.serialize_clients();
        self.send_order_to(player_index, "SyncLobbyClients", &clients);
        log::info!(target: "server", "Client {player_index}: {DUMMY_NAME} said {DUMMY_GREETING} and left.");
    }
}
