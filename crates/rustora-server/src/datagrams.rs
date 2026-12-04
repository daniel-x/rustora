// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The datagrams of a WebTransport client in a game (`rustora_net::compact`), a rustora addition. The client's first
//! batch switches its in-game frames from the reliable stream to datagrams. From then on the server accepts its ticks
//! in order, answers each batch that carries ticks, and repeats the frames for the client until the client
//! acknowledges them. Frames that do not fit into a datagram go over the stream in a compact packet.

use std::time::{Duration, Instant};

use rustora_net::compact::{self, ClientBatch, EntrySender, Payload, ServerBatch, Tick, TickReceiver};
use rustora_net::webtransport::DatagramLink;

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
        }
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
