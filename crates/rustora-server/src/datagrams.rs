// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The datagrams of a WebTransport client in a game (`rustora_net::compact`), a rustora addition. The client's first
//! batch switches its in-game frames from the reliable stream to datagrams. From then on the server accepts its ticks
//! in order, answers each batch that carries ticks, and repeats the frames for the client until the client
//! acknowledges them. Frames that do not fit into a datagram go over the stream in a compact packet.
//!
//! The client gets the pings of `Connection` as datagrams once the server accepted its handshake, in the lobby and in
//! the game, instead of on the stream.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rustora_net::compact::{self, ClientBatch, EntrySender, Payload, ServerBatch, ServerDatagram, Tick, TickReceiver};
use rustora_net::webtransport::DatagramLink;

use crate::connection::{MAX_PING_SAMPLES, PING_INTERVAL};

/// The shortest time after which the server repeats frames the client has not acknowledged.
const MIN_RESEND: Duration = Duration::from_millis(30);

pub struct DatagramState {
    /// The session number, which the datagram events carry.
    pub session: u64,
    link: DatagramLink,
    /// The client switched its in-game frames to datagrams.
    pub active: bool,
    ticks: TickReceiver,
    entries: EntrySender,
    /// A batch must go out: a client batch with ticks wants its answer, or new frames wait.
    due: bool,
    last_sent: Instant,
    /// When the next ping datagram is due; `None` until the server accepted the client's handshake.
    next_ping: Option<Instant>,
    /// The last round trip times of the pings in milliseconds, like the reader thread of a stream keeps them.
    ping_history: VecDeque<i32>,
}

impl DatagramState {
    pub fn new(session: u64, link: DatagramLink) -> DatagramState {
        DatagramState {
            session,
            link,
            active: false,
            ticks: TickReceiver::default(),
            entries: EntrySender::default(),
            due: false,
            last_sent: Instant::now(),
            next_ping: None,
            ping_history: VecDeque::with_capacity(MAX_PING_SAMPLES),
        }
    }

    /// How long the server may wait before the next ping datagram is due.
    pub fn time_to_ping(&self, now: Instant) -> Option<Duration> {
        self.next_ping.map(|next| next.saturating_duration_since(now))
    }

    /// Starts the ping datagrams after the handshake, the first one at once.
    pub fn start_pings(&mut self, now: Instant) {
        self.next_ping = Some(now);
    }

    /// The ping datagrams have started.
    pub fn pings_started(&self) -> bool {
        self.next_ping.is_some()
    }

    /// Sends a ping datagram with the server's run time `now_ms` when one is due.
    pub fn send_ping(&mut self, now: Instant, now_ms: u64) {
        if self.time_to_ping(now) == Some(Duration::ZERO) {
            self.next_ping = Some(now + PING_INTERVAL);
            self.link.send(ServerDatagram::Ping { timestamp: now_ms }.encode());
        }
    }

    /// Takes the answer to the ping of `timestamp`, which arrived at `received_ms`; returns the ping history.
    pub fn receive_pong(&mut self, timestamp: u64, received_ms: u64) -> Vec<i32> {
        if self.ping_history.len() == MAX_PING_SAMPLES {
            self.ping_history.pop_front();
        }
        self.ping_history
            .push_back((received_ms as i64).wrapping_sub(timestamp as i64) as i32);
        self.ping_history.iter().copied().collect()
    }

    /// Takes a client batch: its acknowledgement and the ticks that follow the accepted ones. The first batch makes
    /// the state active.
    pub fn accept(&mut self, batch: ClientBatch) -> Vec<Tick> {
        self.active = true;
        self.entries.acknowledge(batch.ack_seq);
        self.due |= !batch.ticks.is_empty();
        self.ticks.accept(batch)
    }

    /// Queues a frame for the client: `data` is the data of an OpenRA frame from `from` after its frame number.
    pub fn push(&mut self, from: i32, frame: i32, data: &[u8]) {
        self.entries.push(from, frame, Payload::from_frame(from, frame, data));
        self.due = true;
    }

    fn resend_interval(&self) -> Duration {
        MIN_RESEND.max(self.link.rtt() * 5 / 4)
    }

    /// How long the server may wait before [`DatagramState::flush`] has something to send.
    pub fn time_to_flush(&self, now: Instant) -> Option<Duration> {
        if self.due {
            Some(Duration::ZERO)
        } else if self.entries.has_pending() {
            Some((self.last_sent + self.resend_interval()).saturating_duration_since(now))
        } else {
            None
        }
    }

    /// An empty server batch, which on the stream tells the client that the frames before it went over the stream.
    pub fn marker(&self, order_latency: i32) -> Vec<u8> {
        let batch = ServerBatch {
            ack_tick: self.ticks.last(),
            order_latency,
            entries: Vec::new(),
        };
        compact::stream_packet(&batch.encode())
    }

    /// Sends the due batch as a datagram. Returns the frame data of a stream packet instead when the batch does not
    /// fit into a datagram.
    pub fn flush(&mut self, order_latency: i32, now: Instant) -> Option<Vec<u8>> {
        if self.time_to_flush(now) != Some(Duration::ZERO) {
            return None;
        }
        self.due = false;
        self.last_sent = now;
        let mut batch = ServerBatch {
            ack_tick: self.ticks.last(),
            order_latency,
            entries: self.entries.pending(),
        };
        let datagram = batch.encode();
        if datagram.len() <= self.link.max_size() {
            self.link.send(datagram);
            return None;
        }
        batch.entries = self.entries.take_for_stream();
        Some(compact::stream_packet(&batch.encode()))
    }
}
