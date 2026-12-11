// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The datagrams of a WebTransport client in a game (`rustora_net::compact`), a rustora addition. The client's first
//! batch switches its in-game frames from the reliable stream to datagrams. From then on the server accepts its ticks
//! in order and repeats the frames for the client until the client acknowledges them.
//!
//! The server sends a batch when all clients have sent their orders for a further frame, so the client gets one batch
//! per net frame with the frames of all other clients and the acknowledgement of its own tick. Frames and
//! acknowledgements wait at most the coalescing time, and unacknowledged frames get repeated after 1.25 round trips.
//! A batch that does not fit into one datagram goes as several; a frame that alone does not fit goes over the stream
//! in a compact packet, together with the frames before it.
//!
//! The client gets the pings of `Connection` as datagrams once the server accepted its handshake, in the lobby and in
//! the game, instead of on the stream.

use std::collections::VecDeque;
use std::time::Duration;
use web_time::Instant;

use rustora_net::compact::{self, ClientBatch, EntrySender, Payload, ServerBatch, ServerDatagram, Tick, TickReceiver};
use rustora_net::webtransport::DatagramLink;

use crate::connection::{MAX_PING_SAMPLES, PING_INTERVAL};

/// The shortest time after which the server repeats frames the client has not acknowledged.
const MIN_RESEND: Duration = Duration::from_millis(30);
/// The most datagrams of one flush. Further frames wait for the next one.
const MAX_DATAGRAMS_PER_FLUSH: usize = 4;

/// The datagrams of a client and their bytes, for the log.
#[derive(Clone, Copy, Debug, Default)]
pub struct DatagramTraffic {
    pub received: u64,
    pub received_bytes: u64,
    pub sent: u64,
    pub sent_bytes: u64,
}

pub struct DatagramState {
    /// The session number, which the datagram events carry.
    pub session: u64,
    link: DatagramLink,
    /// The client switched its in-game frames to datagrams.
    pub active: bool,
    ticks: TickReceiver,
    /// The last tick that the next batch acknowledges, see [`DatagramState::acknowledge`].
    ack_tick: i32,
    entries: EntrySender,
    /// Since when frames or a tick acknowledgement wait that no batch carried yet.
    unsent_since: Option<Instant>,
    /// The client repeated ticks that the last batch acknowledged, so it missed that batch.
    ack_missed: bool,
    /// The tick acknowledgement of the last batch.
    sent_ack: i32,
    /// The last entry that a batch carried.
    sent_seq: u64,
    /// The frame for which all clients had sent their orders at the last flush.
    flushed_frame: i32,
    last_sent: Instant,
    /// When the next ping datagram is due; `None` until the server accepted the client's handshake.
    next_ping: Option<Instant>,
    /// The last round trip times of the pings in milliseconds, like the reader thread of a stream keeps them.
    ping_history: VecDeque<i32>,
    pub traffic: DatagramTraffic,
}

impl DatagramState {
    pub fn new(session: u64, link: DatagramLink) -> DatagramState {
        DatagramState {
            session,
            link,
            active: false,
            ticks: TickReceiver::default(),
            ack_tick: 0,
            entries: EntrySender::default(),
            unsent_since: None,
            ack_missed: false,
            sent_ack: 0,
            sent_seq: 0,
            flushed_frame: 0,
            last_sent: Instant::now(),
            next_ping: None,
            ping_history: VecDeque::with_capacity(MAX_PING_SAMPLES),
            traffic: DatagramTraffic::default(),
        }
    }

    fn send(&mut self, datagram: Vec<u8>) {
        self.traffic.sent += 1;
        self.traffic.sent_bytes += datagram.len() as u64;
        self.link.send(datagram);
    }

    /// Counts a datagram of `bytes` from the client.
    pub fn count_received(&mut self, bytes: usize) {
        self.traffic.received += 1;
        self.traffic.received_bytes += bytes as u64;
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
            self.send(ServerDatagram::Ping { timestamp: now_ms }.encode());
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
    /// the state active. The ticks stay unacknowledged until [`DatagramState::acknowledge`].
    pub fn accept(&mut self, batch: ClientBatch) -> Vec<Tick> {
        self.active = true;
        self.entries.acknowledge(batch.ack_seq);
        self.ack_missed |= batch.ticks.last().is_some_and(|t| t.frame <= self.sent_ack);
        self.ticks.accept(batch)
    }

    /// The last tick that [`DatagramState::accept`] returned, 0 for none.
    pub fn last_tick(&self) -> i32 {
        self.ticks.last()
    }

    /// Acknowledges the ticks up to `tick` with the next batch, which goes out as new data at `now`.
    pub fn acknowledge(&mut self, tick: i32, now: Instant) {
        if tick > self.ack_tick {
            self.ack_tick = tick;
            self.unsent_since.get_or_insert(now);
        }
    }

    /// An acknowledgement that no batch carried yet waits.
    pub fn has_unsent_ack(&self) -> bool {
        self.ack_tick != self.sent_ack
    }

    /// Queues a frame for the client: `data` is the data of an OpenRA frame from `from` after its frame number.
    pub fn push(&mut self, from: i32, frame: i32, data: &[u8], now: Instant) {
        self.entries.push(from, frame, Payload::from_frame(from, frame, data));
        self.unsent_since.get_or_insert(now);
    }

    fn resend_interval(&self) -> Duration {
        MIN_RESEND.max(self.link.rtt() * 5 / 4)
    }

    /// How long the server may wait before [`DatagramState::flush`] has something to send, when all clients have sent
    /// their orders up to `complete_frame` and new data may wait for `coalescing`. Entries that a batch carried get
    /// repeated after the resend interval until the client acknowledges them.
    pub fn time_to_flush(&self, now: Instant, complete_frame: i32, coalescing: Duration) -> Option<Duration> {
        let fresh = self.unsent_since.map(|since| {
            if complete_frame > self.flushed_frame {
                Duration::ZERO
            } else {
                (since + coalescing).saturating_duration_since(now)
            }
        });
        let missed = self.ack_missed.then_some(Duration::ZERO);
        let resend = self
            .entries
            .first_pending()
            .filter(|&seq| seq <= self.sent_seq)
            .map(|_| (self.last_sent + self.resend_interval()).saturating_duration_since(now));
        [fresh, missed, resend].into_iter().flatten().min()
    }

    /// An empty server batch, which on the stream tells the client that the frames before it went over the stream.
    pub fn marker(&self, order_latency: i32) -> Vec<u8> {
        let batch = ServerBatch {
            ack_tick: self.ack_tick,
            order_latency,
            entries: Vec::new(),
        };
        compact::stream_packet(&batch.encode())
    }

    /// Sends the due batch as datagrams, see [`DatagramState::time_to_flush`]. Returns the frame data of a stream
    /// packet when a frame does not fit into a datagram.
    pub fn flush(&mut self, order_latency: i32, complete_frame: i32, coalescing: Duration, now: Instant) -> Option<Vec<u8>> {
        if self.unsent_since.is_none() {
            self.flushed_frame = complete_frame;
        }
        if self.time_to_flush(now, complete_frame, coalescing) != Some(Duration::ZERO) {
            return None;
        }
        let ack_tick = self.ack_tick;
        self.unsent_since = None;
        self.ack_missed = false;
        self.sent_ack = ack_tick;
        self.flushed_frame = complete_frame;
        self.last_sent = now;
        let pending = self.entries.pending();
        let max = self.link.max_size();
        let (mut start, mut sent, mut stream_through) = (0, 0, None);
        loop {
            let (datagram, n) = ServerBatch::encode_limited(ack_tick, order_latency, &pending[start..], max);
            if n == 0 && start < pending.len() {
                stream_through = Some(pending[start].seq);
                start += 1;
            } else {
                self.send(datagram);
                sent += 1;
                start += n;
            }
            let done = start == pending.len() && (sent > 0 || stream_through.is_some());
            if done || sent == MAX_DATAGRAMS_PER_FLUSH {
                break;
            }
        }
        if let Some(e) = start.checked_sub(1).and_then(|last| pending.get(last)) {
            self.sent_seq = self.sent_seq.max(e.seq);
        }
        if start < pending.len() {
            self.unsent_since = Some(now);
        }
        stream_through.map(|seq| {
            let batch = ServerBatch {
                ack_tick,
                order_latency,
                entries: self.entries.take_for_stream_through(seq),
            };
            compact::stream_packet(&batch.encode())
        })
    }
}
