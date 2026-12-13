// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Announces the game to LAN clients and, when `AdvertiseOnline` is set, to the master server
//! (`OpenRA.Mods.Common/ServerTraits/MasterServerPinger.cs`) and, a rustora addition, in the IRC channel
//! `irc::SERVERS_CHANNEL` (see `rustora_net::irc_games`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use rustora_core::world_types::MersenneTwister;
use rustora_net::beacon::{Beacon, DISCOVERY_PORT, LAN_GAME_BEACON};
use rustora_net::irc::{self, IrcClient, IrcConfig, IrcEvent, NICK_LEN};
use rustora_net::irc_games::{self, now_millis};
use rustora_server_core::connection::Event;
use rustora_server_core::server::Server;

const MASTER_PING_INTERVAL: u64 = 3 * 60 * 1000;
const RATE_LIMIT_INTERVAL: u64 = 1000;
const NO_PORT_FORWARD: &str = "notification-no-port-forward";
const BLACKLISTED_TITLE: &str = "notification-blacklisted-server-name";
const INVALID_ERROR_CODE: &str = "notification-invalid-error-code";
const CONNECTED: &str = "notification-master-server-connected";
const ERROR: &str = "notification-master-server-error";
const GAME_OFFLINE: &str = "notification-game-offline";
/// The shortest time between two advertisements in IRC, against flooding the channel.
const IRC_RATE_LIMIT: u64 = 5000;
/// The longest time between two advertisements in IRC; clients drop a game that is silent for longer, see
/// `rustora_client::irc_games`.
const IRC_INTERVAL: u64 = 60_000;
/// The time before a lost IRC connection is tried again.
const IRC_RETRY_DELAY: u64 = 60_000;
const IRC_NICK_PREFIX: &str = "ora_srv_";

/// The connection that advertises the game in IRC.
#[derive(Default)]
struct IrcAdvertiser {
    client: Option<IrcClient>,
    joined: bool,
    /// An advertisement waits for the rate limit.
    pending: bool,
    last_sent: Option<u64>,
    retry_at: u64,
}

pub struct MasterServerPinger {
    beacon: Option<Beacon>,
    session_guid: String,
    last_ping: u64,
    /// The last change of the game, from [`Server::lobby_changed_at`] or every `MASTER_PING_INTERVAL`.
    last_changed: u64,
    is_initial_ping: Arc<AtomicBool>,
    is_busy: Arc<AtomicBool>,
    is_multiplayer: bool,
    /// The seed of the IRC nicks.
    nick_seed: u32,
    irc: IrcAdvertiser,
}

impl MasterServerPinger {
    /// Starts the LAN beacon. Failure only means that LAN clients will not see the game.
    pub fn start(random: &mut MersenneTwister, is_multiplayer: bool) -> MasterServerPinger {
        let advertised_port = random.next_range(2048, 60000) as u16;
        let beacon = is_multiplayer
            .then(|| {
                Beacon::start(LAN_GAME_BEACON, DISCOVERY_PORT, advertised_port)
                    .inspect_err(|e| log::info!(target: "server", "LAN beacon failed: {e}"))
                    .ok()
            })
            .flatten();
        MasterServerPinger {
            beacon,
            session_guid: format!("{:016x}", process_random()),
            last_ping: 0,
            last_changed: 0,
            is_initial_ping: Arc::new(AtomicBool::new(true)),
            is_busy: Arc::new(AtomicBool::new(false)),
            is_multiplayer,
            nick_seed: process_random() as u32,
            irc: IrcAdvertiser::default(),
        }
    }
}

/// A random number that differs between servers started at the same time, whose `random` seeds can be equal.
fn process_random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.finish()
}

/// The messages to show after the first answer of the master server, an optional `[code]message` text.
pub fn parse_master_response(text: &str) -> Vec<String> {
    let mut out = vec![CONNECTED.to_string()];
    let text = text.trim();
    if text.is_empty() {
        return out;
    }
    let parsed = text
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .and_then(|(code, message)| {
            let code: i32 = code.parse().ok()?;
            Some((code, message.trim()))
        });
    let (code, message) = match parsed {
        Some(p) => p,
        None => (0, INVALID_ERROR_CODE),
    };
    if code != 0 {
        out.push(
            match code {
                1 => NO_PORT_FORWARD,
                2 => BLACKLISTED_TITLE,
                _ => message,
            }
            .to_string(),
        );
        if code > 0 {
            out.push(GAME_OFFLINE.to_string());
        }
    }
    out
}

/// `UpdateMasterServer` on a thread. Messages come back to the server thread as events.
fn update_master_server(url: String, data: String, events: Sender<Event>, initial: Arc<AtomicBool>, busy: Arc<AtomicBool>) {
    busy.store(true, Ordering::Relaxed);
    std::thread::spawn(move || {
        let messages = match rustora_net::web::post(&url, &data) {
            Ok(text) if initial.swap(false, Ordering::Relaxed) => {
                if !text.trim().is_empty() {
                    log::info!(target: "server", "Master server: {text}");
                }
                parse_master_response(&text)
            }
            Ok(_) => Vec::new(),
            Err(e) => {
                log::info!(target: "server", "Master server: {e}");
                vec![ERROR.to_string()]
            }
        };
        for m in messages {
            let _ = events.send(Event::MasterServerMessage(m));
        }
        busy.store(false, Ordering::Relaxed);
    });
}

impl MasterServerPinger {
    fn post_to_master_server(&self, server: &Server, data: String) {
        update_master_server(
            server.settings.server_advertise_url.clone(),
            data,
            server.events_sender(),
            self.is_initial_ping.clone(),
            self.is_busy.clone(),
        );
    }

    /// `MasterServerPinger.Tick`, and the IRC advertisement.
    pub fn tick(&mut self, server: &Server) {
        let now = server.run_time();
        self.last_changed = self.last_changed.max(server.lobby_changed_at);
        if now.saturating_sub(self.last_changed) > MASTER_PING_INTERVAL {
            self.last_changed = now;
        }
        let changed = self.last_changed > self.last_ping && now.saturating_sub(self.last_ping) > RATE_LIMIT_INTERVAL;
        let first = self.is_initial_ping.load(Ordering::Relaxed);
        if !self.is_busy.load(Ordering::Relaxed) && (changed || first) {
            let game = server.game_server();
            if server.settings.advertise_online {
                self.post_to_master_server(server, game.to_post_data(None));
            } else {
                self.is_initial_ping.store(false, Ordering::Relaxed);
            }
            if let Some(beacon) = &self.beacon {
                beacon.set_data(&game.to_post_data(Some(&self.session_guid)));
            }
            self.irc.pending = true;
            self.last_ping = now;
        }
        self.irc_tick(server);
    }

    /// The nick of attempt `attempt`: `ora_srv_` and 8 hex digits.
    fn irc_config(seed: u32) -> IrcConfig {
        IrcConfig {
            channels: vec![irc::SERVERS_CHANNEL.to_string()],
            nick: Box::new(move |attempt| {
                let nick = format!(
                    "{IRC_NICK_PREFIX}{:08x}",
                    seed.wrapping_add(attempt - 1).wrapping_mul(2_654_435_761)
                );
                nick.chars().take(NICK_LEN).collect()
            }),
            real_name: "rustora game server".into(),
            ipv4_only: true,
        }
    }

    /// Keeps the IRC connection up while the game is advertised online, answers queries, and sends the pending
    /// advertisement once the rate limit allows.
    fn irc_tick(&mut self, server: &Server) {
        if !server.settings.advertise_online || !server.settings.irc_advertisement || !self.is_multiplayer {
            return;
        }
        let now = server.run_time();
        let seed = self.nick_seed;
        let advertiser = &mut self.irc;
        if advertiser.client.is_none() && now >= advertiser.retry_at {
            advertiser.client = Some(IrcClient::connect(Self::irc_config(seed)));
        }
        for event in advertiser.client.as_ref().map(IrcClient::poll).unwrap_or_default() {
            match event {
                IrcEvent::Joined { .. } => {
                    log::info!(target: "server", "Advertising the game in {}", irc::SERVERS_CHANNEL);
                    advertiser.joined = true;
                    advertiser.pending = true;
                }
                IrcEvent::Message {
                    channel: Some(_), text, ..
                } if irc_games::is_query(&text, now_millis()) => {
                    advertiser.pending = true;
                }
                IrcEvent::Disconnected(reason) => {
                    log::info!(target: "server", "IRC: {reason}");
                    advertiser.client = None;
                    advertiser.joined = false;
                    advertiser.retry_at = now + IRC_RETRY_DELAY;
                }
                IrcEvent::Message { .. } | IrcEvent::Users { .. } => {}
            }
        }
        let since_last = advertiser.last_sent.map(|t| now.saturating_sub(t));
        if since_last.is_some_and(|t| t >= IRC_INTERVAL) {
            advertiser.pending = true;
        }
        let allowed = since_last.is_none_or(|t| t >= IRC_RATE_LIMIT);
        if advertiser.joined && advertiser.pending && allowed {
            advertiser.pending = false;
            advertiser.last_sent = Some(now);
            self.send_irc_advertisement(server);
        }
    }

    fn send_irc_advertisement(&self, server: &Server) {
        if let (Some(client), true) = (&self.irc.client, self.irc.joined) {
            let line = irc_games::advertisement(&server.game_server(), &self.session_guid, now_millis());
            client.send(irc::SERVERS_CHANNEL, &line);
        }
    }

    /// `ServerShutdown` of the pinger: removes the game from the lists.
    pub fn shutdown(&mut self, server: &Server) {
        if server.settings.advertise_online {
            self.post_to_master_server(server, server.game_server().to_post_data(None));
        }
        self.send_irc_advertisement(server);
        self.irc = IrcAdvertiser::default();
        if let Some(beacon) = self.beacon.take() {
            beacon.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_responses() {
        assert_eq!(parse_master_response(""), [CONNECTED]);
        assert_eq!(parse_master_response("[0]fine"), [CONNECTED]);
        assert_eq!(parse_master_response("[1]x"), [CONNECTED, NO_PORT_FORWARD, GAME_OFFLINE]);
        assert_eq!(parse_master_response("[-5]warning text"), [CONNECTED, "warning text"]);
        assert_eq!(parse_master_response("no code"), [CONNECTED]);
    }
}
