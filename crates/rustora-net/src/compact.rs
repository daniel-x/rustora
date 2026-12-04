// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The compact binary messages of the WebTransport game protocol, a rustora addition that OpenRA does not have.
//! `docs/webtransport-protocol.md` specifies them; this module and the document must agree.
//!
//! In a game, a client sends a [`ClientBatch`] with the orders of all ticks that the server has not acknowledged yet,
//! and the server answers each one with a [`ServerBatch`] that acknowledges the last tick it accepted and carries the
//! frames for the client that the client has not acknowledged yet. Both travel as datagrams, or as a
//! [`order_type::COMPACT`] packet on the reliable stream when they do not fit into a datagram.

use std::collections::VecDeque;

use rustora_core::world_types::{CPos, WPos};

use crate::NetError;
use crate::binary::{Reader, Writer};
use crate::order::{Packet, RawOrder, RawTarget, fields, order_type};

/// The version of the compact protocol that a server announces in its handshake.
pub const PROTOCOL_VERSION: i32 = 1;

const CLIENT_BATCH: u8 = 1;
const SERVER_BATCH: u8 = 2;
const PING: u8 = 3;
const PONG: u8 = 4;

/// The extension of a client that answers ping datagrams, in `WebTransportExtensions` of its `HandshakeResponse`.
pub const EXTENSION_PINGS: &str = "Pings";

/// The batch flag of a client batch whose first tick is the first tick the client sends at all.
const FIRST_TICK: u64 = 1;

/// The order flag of an order of type [`order_type::HANDSHAKE`], which carries only its name and target string.
const HANDSHAKE_ORDER: u64 = 0x200;

const PAYLOAD_ORDERS: u8 = 0;
const PAYLOAD_SYNC: u8 = 1;
const PAYLOAD_DISCONNECT: u8 = 2;
const PAYLOAD_RAW: u8 = 3;

const TARGET_ACTOR: u8 = 1;
const TARGET_TERRAIN: u8 = 2;
const TARGET_FROZEN_ACTOR: u8 = 3;

/// The order names that travel as their index plus one, in protocol version 1; other names travel as text. Changing
/// this list changes the protocol, so names are only appended, together with a new [`PROTOCOL_VERSION`].
pub const ORDER_NAMES: [&str; 84] = [
    "Move",
    "AttackMove",
    "AssaultMove",
    "Attack",
    "ForceAttack",
    "Stop",
    "Scatter",
    "Guard",
    "StartProduction",
    "PauseProduction",
    "CancelProduction",
    "PlaceBuilding",
    "LineBuild",
    "SetRallyPoint",
    "PrimaryProducer",
    "Sell",
    "RepairBuilding",
    "PowerDown",
    "Repair",
    "RepairNear",
    "RepairBridge",
    "Harvest",
    "Dock",
    "ForceDock",
    "ReturnToBase",
    "Deploy",
    "DeployTransform",
    "GrantConditionOnDeploy",
    "Unload",
    "EnterTransport",
    "SetUnitStance",
    "CaptureActor",
    "Infiltrate",
    "Disguise",
    "DeliverCash",
    "DeliverUnit",
    "PickupUnit",
    "Land",
    "Enter",
    "ForceEnter",
    "Rearm",
    "InstantRepair",
    "PlaceMine",
    "BeginMinefield",
    "PlaceMinefield",
    "PortableChronoTeleport",
    "PortableChronoDeploy",
    "Detonate",
    "DetonateAttack",
    "PlaceBeacon",
    "Chronoshift",
    "AdvancedChronoshift",
    "NukePowerInfoOrder",
    "IonCannonPowerInfoOrder",
    "AirstrikePowerInfoOrder",
    "SovietParatroopers",
    "SovietSpyPlane",
    "UkraineParabombs",
    "Surrender",
    "PauseGame",
    "Chat",
    "Command",
    "CreateGameSave",
    "GameSaveTraitData",
    "DevGiveCash",
    "DevGiveCashAll",
    "DevGrowResources",
    "DevFastBuild",
    "DevFastCharge",
    "DevVisibility",
    "DevUnlimitedPower",
    "DevEnableTech",
    "DevBuildAnywhere",
    "DevKill",
    "DevAll",
    "DevLevelUp",
    "DevPlayerExperience",
    "DevGiveExploration",
    "DevResetExploration",
    "DevPathDebug",
    "ProduceActorPower.Fremen",
    "ProduceActorPower.Saboteur",
    "TurretFacing",
    "SetSpawnPoint",
];

/// A sync packet of a client: the sync hash and defeat state after `frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncReport {
    pub frame: i32,
    pub sync_hash: i32,
    pub defeat_state: u64,
}

/// What a client sends for one net frame: its orders, and the sync packets it queued since the previous one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tick {
    pub frame: i32,
    pub orders: Vec<RawOrder>,
    pub syncs: Vec<SyncReport>,
}

/// The message of a client: the ticks the server has not acknowledged, which have consecutive frames, and the
/// acknowledgement of the server's entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientBatch {
    /// The last entry sequence number up to which the client received every entry, 0 for none.
    pub ack_seq: u64,
    /// The client sent no tick before the first tick of this batch.
    pub first: bool,
    pub ticks: Vec<Tick>,
}

/// The data of one frame the server forwards: the data of an OpenRA frame after its frame number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload {
    Orders(Vec<RawOrder>),
    Sync {
        sync_hash: i32,
        defeat_state: u64,
    },
    Disconnect {
        client_id: i32,
    },
    /// Data that the other kinds do not reproduce exactly, as it is.
    Raw(Vec<u8>),
}

/// A frame the server forwards to a client, numbered in the order the server sends them to that client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub seq: u64,
    pub from: i32,
    pub frame: i32,
    pub payload: Payload,
}

/// The message of the server: the acknowledgement of the client's ticks and the entries the client has not
/// acknowledged, with increasing sequence numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerBatch {
    /// The last tick the server accepted from the client, 0 for none.
    pub ack_tick: i32,
    /// The order latency of the game: the server executes the orders of tick `t` at frame `t + order_latency`.
    pub order_latency: i32,
    pub entries: Vec<Entry>,
}

fn invalid(what: &str) -> NetError {
    NetError::Invalid(format!("compact protocol: {what}"))
}

/// A count of elements that each take at least one byte, so a count beyond the remaining data is invalid.
fn read_count(r: &mut Reader<'_>) -> Result<usize, NetError> {
    let n = r.uvar()?;
    if n > r.remaining() as u64 {
        return Err(invalid("count beyond the data"));
    }
    Ok(n as usize)
}

fn read_u32(r: &mut Reader<'_>) -> Result<u32, NetError> {
    u32::try_from(r.uvar()?).map_err(|_| invalid("value beyond 32 bits"))
}

fn read_i32(r: &mut Reader<'_>) -> Result<i32, NetError> {
    i32::try_from(r.ivar()?).map_err(|_| invalid("value beyond 32 bits"))
}

fn write_cell(w: &mut Writer, cell: CPos) {
    w.ivar(cell.x() as i64);
    w.ivar(cell.y() as i64);
    w.u8(cell.layer());
}

fn read_cell(r: &mut Reader<'_>) -> Result<CPos, NetError> {
    let x = read_i32(r)?;
    let y = read_i32(r)?;
    let layer = r.u8()?;
    let cell = CPos::with_layer(x, y, layer);
    if cell.x() != x || cell.y() != y {
        return Err(invalid("cell beyond 12 bits"));
    }
    Ok(cell)
}

fn write_pos(w: &mut Writer, pos: WPos) {
    w.ivar(pos.x as i64);
    w.ivar(pos.y as i64);
    w.ivar(pos.z as i64);
}

fn read_pos(r: &mut Reader<'_>) -> Result<WPos, NetError> {
    Ok(WPos::new(read_i32(r)?, read_i32(r)?, read_i32(r)?))
}

fn write_ids(w: &mut Writer, ids: &[u32]) {
    w.uvar(ids.len() as u64);
    for &id in ids {
        w.uvar(id as u64);
    }
}

fn read_ids(r: &mut Reader<'_>) -> Result<Vec<u32>, NetError> {
    let n = read_count(r)?;
    (0..n).map(|_| read_u32(r)).collect()
}

/// Writes one order: its name as an index into [`ORDER_NAMES`] or as text, its `OrderFields` flags and the fields
/// with varints.
pub fn write_order(w: &mut Writer, o: &RawOrder) {
    match ORDER_NAMES.iter().position(|n| *n == o.order_string) {
        Some(i) => w.uvar(i as u64 + 1),
        None => {
            w.uvar(0);
            w.string(&o.order_string);
        }
    }
    if o.ty == order_type::HANDSHAKE {
        w.uvar(HANDSHAKE_ORDER);
        w.string(o.target_string.as_deref().unwrap_or(""));
        return;
    }
    let flags = o.field_flags();
    w.uvar(flags as u16 as u64);
    if let Some(subject) = o.subject {
        w.uvar(subject as u64);
    }
    match &o.target {
        RawTarget::Invalid => {}
        RawTarget::Actor { id, generation } => {
            w.u8(TARGET_ACTOR);
            w.uvar(*id as u64);
            w.ivar(*generation as i64);
        }
        RawTarget::FrozenActor {
            player_actor_id,
            frozen_id,
        } => {
            w.u8(TARGET_FROZEN_ACTOR);
            w.uvar(*player_actor_id as u64);
            w.uvar(*frozen_id as u64);
        }
        RawTarget::Cell { cell, subcell } => {
            w.u8(TARGET_TERRAIN);
            write_cell(w, *cell);
            w.u8(*subcell);
        }
        RawTarget::Pos { pos, terrain_positions } => {
            w.u8(TARGET_TERRAIN);
            write_pos(w, *pos);
            match terrain_positions {
                None => w.ivar(-1),
                Some(positions) => {
                    w.ivar(positions.len() as i64);
                    for p in positions {
                        write_pos(w, *p);
                    }
                }
            }
        }
    }
    if let Some(s) = &o.target_string {
        w.string(s);
    }
    if let Some(ids) = &o.extra_actors {
        write_ids(w, ids);
    }
    if o.extra_location != CPos::ZERO {
        write_cell(w, o.extra_location);
    }
    if o.extra_data != 0 {
        w.uvar(o.extra_data as u64);
    }
    if let Some(ids) = &o.grouped_actors {
        write_ids(w, ids);
    }
}

/// Reads an order that [`write_order`] wrote.
pub fn read_order(r: &mut Reader<'_>) -> Result<RawOrder, NetError> {
    let order_string = match r.uvar()? {
        0 => r.string()?,
        i => ORDER_NAMES
            .get(i as usize - 1)
            .ok_or_else(|| invalid("unknown order name index"))?
            .to_string(),
    };
    let flags = r.uvar()?;
    if flags == HANDSHAKE_ORDER {
        return Ok(RawOrder::handshake(&order_string, &r.string()?));
    }
    if flags > 0x1ff {
        return Err(invalid("unknown order flags"));
    }
    let has = |bit: i16| flags & bit as u64 != 0;
    let subject = if has(fields::SUBJECT) { Some(read_u32(r)?) } else { None };
    let target = if has(fields::TARGET) {
        match r.u8()? {
            TARGET_ACTOR => RawTarget::Actor {
                id: read_u32(r)?,
                generation: read_i32(r)?,
            },
            TARGET_FROZEN_ACTOR => RawTarget::FrozenActor {
                player_actor_id: read_u32(r)?,
                frozen_id: read_u32(r)?,
            },
            TARGET_TERRAIN if has(fields::TARGET_IS_CELL) => RawTarget::Cell {
                cell: read_cell(r)?,
                subcell: r.u8()?,
            },
            TARGET_TERRAIN => {
                let pos = read_pos(r)?;
                let terrain_positions = match r.ivar()? {
                    -1 => None,
                    n if n >= 0 && n as u64 <= r.remaining() as u64 => Some((0..n).map(|_| read_pos(r)).collect::<Result<Vec<_>, _>>()?),
                    _ => return Err(invalid("bad terrain position count")),
                };
                RawTarget::Pos { pos, terrain_positions }
            }
            _ => return Err(invalid("unknown target type")),
        }
    } else {
        RawTarget::Invalid
    };
    let target_string = if has(fields::TARGET_STRING) { Some(r.string()?) } else { None };
    let extra_actors = if has(fields::EXTRA_ACTORS) { Some(read_ids(r)?) } else { None };
    let extra_location = if has(fields::EXTRA_LOCATION) { read_cell(r)? } else { CPos::ZERO };
    let extra_data = if has(fields::EXTRA_DATA) { read_u32(r)? } else { 0 };
    let grouped_actors = if has(fields::GROUPED) { Some(read_ids(r)?) } else { None };
    let order = RawOrder {
        subject,
        target,
        target_string,
        queued: has(fields::QUEUED),
        extra_actors,
        extra_location,
        extra_data,
        grouped_actors,
        ..RawOrder::new(&order_string)
    };
    if order.field_flags() as u16 as u64 != flags {
        return Err(invalid("order flags that do not match the fields"));
    }
    Ok(order)
}

fn write_orders(w: &mut Writer, orders: &[RawOrder]) {
    w.uvar(orders.len() as u64);
    for o in orders {
        write_order(w, o);
    }
}

fn read_orders(r: &mut Reader<'_>) -> Result<Vec<RawOrder>, NetError> {
    let n = read_count(r)?;
    (0..n).map(|_| read_order(r)).collect()
}

fn order_data(orders: &[RawOrder]) -> Vec<u8> {
    orders.iter().flat_map(RawOrder::serialize).collect()
}

fn sync_data(sync_hash: i32, defeat_state: u64) -> Vec<u8> {
    Packet::serialize_sync(0, sync_hash, defeat_state)[4..].to_vec()
}

impl Tick {
    /// The data of the OpenRA order frame of this tick, after its frame number.
    pub fn order_data(&self) -> Vec<u8> {
        order_data(&self.orders)
    }
}

impl SyncReport {
    /// The data of the OpenRA sync frame, after its frame number.
    pub fn data(&self) -> Vec<u8> {
        sync_data(self.sync_hash, self.defeat_state)
    }
}

impl Payload {
    /// The payload of the data of an OpenRA frame from client `from`, after its frame number. Data that the compact
    /// kinds would not reproduce exactly stays [`Payload::Raw`], so the client gets the same bytes as over TCP.
    pub fn from_frame(from: i32, frame: i32, data: &[u8]) -> Payload {
        let mut packet = frame.to_le_bytes().to_vec();
        packet.extend_from_slice(data);
        let payload = match Packet::parse(from, &packet) {
            Ok(Packet::Orders(p)) => Payload::Orders(p.orders),
            Ok(Packet::Sync {
                sync_hash, defeat_state, ..
            }) => Payload::Sync { sync_hash, defeat_state },
            Ok(Packet::Disconnect { client_id, .. }) => Payload::Disconnect { client_id },
            _ => return Payload::Raw(data.to_vec()),
        };
        if payload.frame_data() == data {
            payload
        } else {
            Payload::Raw(data.to_vec())
        }
    }

    /// The data of the OpenRA frame, after its frame number.
    pub fn frame_data(&self) -> Vec<u8> {
        match self {
            Payload::Orders(orders) => order_data(orders),
            Payload::Sync { sync_hash, defeat_state } => sync_data(*sync_hash, *defeat_state),
            Payload::Disconnect { client_id } => {
                let mut data = vec![order_type::DISCONNECT];
                data.extend_from_slice(&client_id.to_le_bytes());
                data
            }
            Payload::Raw(data) => data.clone(),
        }
    }

    fn write(&self, w: &mut Writer) {
        match self {
            Payload::Orders(orders) => {
                w.u8(PAYLOAD_ORDERS);
                write_orders(w, orders);
            }
            Payload::Sync { sync_hash, defeat_state } => {
                w.u8(PAYLOAD_SYNC);
                w.i32(*sync_hash);
                w.uvar(*defeat_state);
            }
            Payload::Disconnect { client_id } => {
                w.u8(PAYLOAD_DISCONNECT);
                w.uvar(*client_id as u32 as u64);
            }
            Payload::Raw(data) => {
                w.u8(PAYLOAD_RAW);
                w.uvar(data.len() as u64);
                w.data.extend_from_slice(data);
            }
        }
    }

    fn read(r: &mut Reader<'_>) -> Result<Payload, NetError> {
        Ok(match r.u8()? {
            PAYLOAD_ORDERS => Payload::Orders(read_orders(r)?),
            PAYLOAD_SYNC => Payload::Sync {
                sync_hash: r.i32()?,
                defeat_state: r.uvar()?,
            },
            PAYLOAD_DISCONNECT => Payload::Disconnect {
                client_id: read_u32(r)? as i32,
            },
            PAYLOAD_RAW => {
                let n = read_count(r)?;
                Payload::Raw(r.bytes(n)?.to_vec())
            }
            _ => return Err(invalid("unknown payload kind")),
        })
    }
}

impl ClientBatch {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(CLIENT_BATCH);
        w.uvar(self.ack_seq);
        w.uvar(if self.first { FIRST_TICK } else { 0 });
        w.ivar(self.ticks.first().map_or(0, |t| t.frame) as i64);
        w.uvar(self.ticks.len() as u64);
        for tick in &self.ticks {
            write_orders(&mut w, &tick.orders);
            w.uvar(tick.syncs.len() as u64);
            for s in &tick.syncs {
                w.ivar(s.frame as i64 - tick.frame as i64);
                w.i32(s.sync_hash);
                w.uvar(s.defeat_state);
            }
        }
        w.data
    }

    pub fn decode(data: &[u8]) -> Result<ClientBatch, NetError> {
        let mut r = Reader::new(data);
        if r.u8()? != CLIENT_BATCH {
            return Err(invalid("not a client batch"));
        }
        let ack_seq = r.uvar()?;
        let flags = r.uvar()?;
        if flags & !FIRST_TICK != 0 {
            return Err(invalid("unknown batch flags"));
        }
        let first_frame = read_i32(&mut r)?;
        let n = read_count(&mut r)?;
        let mut ticks = Vec::with_capacity(n);
        for i in 0..n {
            let frame = first_frame.checked_add(i as i32).ok_or_else(|| invalid("frame overflow"))?;
            let orders = read_orders(&mut r)?;
            let syncs = (0..read_count(&mut r)?)
                .map(|_| {
                    let offset = read_i32(&mut r)?;
                    Ok(SyncReport {
                        frame: frame.checked_add(offset).ok_or_else(|| invalid("frame overflow"))?,
                        sync_hash: r.i32()?,
                        defeat_state: r.uvar()?,
                    })
                })
                .collect::<Result<Vec<_>, NetError>>()?;
            ticks.push(Tick { frame, orders, syncs });
        }
        if r.remaining() != 0 {
            return Err(invalid("data after the batch"));
        }
        Ok(ClientBatch {
            ack_seq,
            first: flags & FIRST_TICK != 0,
            ticks,
        })
    }
}

impl ServerBatch {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(SERVER_BATCH);
        w.ivar(self.ack_tick as i64);
        w.uvar(self.order_latency as u32 as u64);
        w.uvar(self.entries.len() as u64);
        let (mut seq, mut frame) = (0u64, 0i64);
        for e in &self.entries {
            w.uvar(e.seq - seq);
            w.uvar(e.from as u32 as u64);
            w.ivar(e.frame as i64 - frame);
            e.payload.write(&mut w);
            seq = e.seq;
            frame = e.frame as i64;
        }
        w.data
    }

    pub fn decode(data: &[u8]) -> Result<ServerBatch, NetError> {
        let mut r = Reader::new(data);
        if r.u8()? != SERVER_BATCH {
            return Err(invalid("not a server batch"));
        }
        let ack_tick = read_i32(&mut r)?;
        let order_latency = read_u32(&mut r)? as i32;
        let n = read_count(&mut r)?;
        let (mut seq, mut frame) = (0u64, 0i32);
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n {
            let step = r.uvar()?;
            if step == 0 {
                return Err(invalid("entry sequence numbers that do not increase"));
            }
            seq = seq.checked_add(step).ok_or_else(|| invalid("sequence overflow"))?;
            let from = read_u32(&mut r)? as i32;
            frame = frame.checked_add(read_i32(&mut r)?).ok_or_else(|| invalid("frame overflow"))?;
            entries.push(Entry {
                seq,
                from,
                frame,
                payload: Payload::read(&mut r)?,
            });
        }
        if r.remaining() != 0 {
            return Err(invalid("data after the batch"));
        }
        Ok(ServerBatch {
            ack_tick,
            order_latency,
            entries,
        })
    }
}

/// A datagram that the server sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerDatagram {
    Batch(ServerBatch),
    /// The server's clock in milliseconds, which the client sends back in a [`ClientDatagram::Pong`].
    Ping {
        timestamp: u64,
    },
}

/// A datagram that the client sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientDatagram {
    Batch(ClientBatch),
    /// The answer to a [`ServerDatagram::Ping`] with its timestamp and the order queue length of OpenRA's ping
    /// response.
    Pong {
        timestamp: u64,
        queue_length: u8,
    },
}

/// Reads the varints of a ping or pong after its kind.
fn read_ping_fields<const N: usize>(data: &[u8], kind: u8) -> Result<[u64; N], NetError> {
    let mut r = Reader::new(data);
    if r.u8()? != kind {
        return Err(invalid("unexpected datagram kind"));
    }
    let mut fields = [0; N];
    for f in &mut fields {
        *f = r.uvar()?;
    }
    if r.remaining() != 0 {
        return Err(invalid("data after the datagram"));
    }
    Ok(fields)
}

impl ServerDatagram {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ServerDatagram::Batch(batch) => batch.encode(),
            ServerDatagram::Ping { timestamp } => {
                let mut w = Writer::default();
                w.u8(PING);
                w.uvar(*timestamp);
                w.data
            }
        }
    }

    pub fn decode(data: &[u8]) -> Result<ServerDatagram, NetError> {
        match data.first() {
            Some(&PING) => {
                let [timestamp] = read_ping_fields(data, PING)?;
                Ok(ServerDatagram::Ping { timestamp })
            }
            _ => ServerBatch::decode(data).map(ServerDatagram::Batch),
        }
    }
}

impl ClientDatagram {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ClientDatagram::Batch(batch) => batch.encode(),
            ClientDatagram::Pong { timestamp, queue_length } => {
                let mut w = Writer::default();
                w.u8(PONG);
                w.uvar(*timestamp);
                w.uvar(u64::from(*queue_length));
                w.data
            }
        }
    }

    pub fn decode(data: &[u8]) -> Result<ClientDatagram, NetError> {
        match data.first() {
            Some(&PONG) => {
                let [timestamp, queue_length] = read_ping_fields(data, PONG)?;
                let queue_length = u8::try_from(queue_length).map_err(|_| invalid("queue length out of range"))?;
                Ok(ClientDatagram::Pong { timestamp, queue_length })
            }
            _ => ClientBatch::decode(data).map(ClientDatagram::Batch),
        }
    }
}

/// The frame data of the frame 0 packet that carries an encoded batch on the reliable stream.
pub fn stream_packet(batch: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(batch.len() + 1);
    data.push(order_type::COMPACT);
    data.extend_from_slice(batch);
    data
}

/// The encoded batch in the data of a frame 0 packet, if it is a [`stream_packet`].
pub fn from_stream_packet(data: &[u8]) -> Option<&[u8]> {
    data.split_first()
        .filter(|(ty, _)| **ty == order_type::COMPACT)
        .map(|(_, batch)| batch)
}

/// The client's side of the tick acknowledgement: keeps the ticks the server has not acknowledged yet.
#[derive(Debug, Default)]
pub struct TickSender {
    pending: VecDeque<Tick>,
    /// The last acknowledged frame, set to the frame before the first tick when that tick is queued.
    last_acked: Option<i32>,
    last_queued: Option<i32>,
    /// Ticks went out before the first pending tick.
    sent_before: bool,
}

impl TickSender {
    /// Queues the tick of the next net frame.
    pub fn push(&mut self, tick: Tick) {
        self.last_acked.get_or_insert(tick.frame - 1);
        self.last_queued = Some(tick.frame);
        self.pending.push_back(tick);
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The batch of all pending ticks.
    pub fn batch(&self, ack_seq: u64) -> ClientBatch {
        ClientBatch {
            ack_seq,
            first: !self.sent_before,
            ticks: self.pending.iter().cloned().collect(),
        }
    }

    /// The batch of all pending ticks for the reliable stream, after which they are no longer pending.
    pub fn take_for_stream(&mut self, ack_seq: u64) -> ClientBatch {
        let batch = self.batch(ack_seq);
        self.pending.clear();
        self.sent_before = true;
        batch
    }

    /// Takes the acknowledgement of the server and returns the frames it acknowledges for the first time, in order.
    pub fn acknowledge(&mut self, ack_tick: i32) -> Vec<i32> {
        let (Some(last_acked), Some(last_queued)) = (self.last_acked, self.last_queued) else {
            return Vec::new();
        };
        let ack_tick = ack_tick.min(last_queued);
        if ack_tick <= last_acked {
            return Vec::new();
        }
        while self.pending.front().is_some_and(|t| t.frame <= ack_tick) {
            self.pending.pop_front();
            self.sent_before = true;
        }
        self.last_acked = Some(ack_tick);
        (last_acked + 1..=ack_tick).collect()
    }
}

/// The server's side of the tick acknowledgement: accepts each tick of a client once and in order.
#[derive(Debug, Default)]
pub struct TickReceiver {
    last: Option<i32>,
}

impl TickReceiver {
    /// The ticks of `batch` that follow the last accepted one without a gap. A batch with a gap gets accepted later,
    /// when the client repeats it.
    pub fn accept(&mut self, batch: ClientBatch) -> Vec<Tick> {
        let Some(first) = batch.ticks.first().map(|t| t.frame) else {
            return Vec::new();
        };
        let next = match self.last {
            Some(last) => last + 1,
            None if batch.first => first,
            None => return Vec::new(),
        };
        if first > next {
            return Vec::new();
        }
        let accepted: Vec<Tick> = batch.ticks.into_iter().filter(|t| t.frame >= next).collect();
        if let Some(t) = accepted.last() {
            self.last = Some(t.frame);
        }
        accepted
    }

    /// The last accepted tick, 0 for none.
    pub fn last(&self) -> i32 {
        self.last.unwrap_or(0)
    }
}

/// The server's side of the entry acknowledgement: numbers the entries for one client and keeps the ones the client
/// has not acknowledged yet.
#[derive(Debug)]
pub struct EntrySender {
    next_seq: u64,
    pending: VecDeque<Entry>,
}

impl Default for EntrySender {
    fn default() -> Self {
        EntrySender {
            next_seq: 1,
            pending: VecDeque::new(),
        }
    }
}

impl EntrySender {
    pub fn push(&mut self, from: i32, frame: i32, payload: Payload) {
        self.pending.push_back(Entry {
            seq: self.next_seq,
            from,
            frame,
            payload,
        });
        self.next_seq += 1;
    }

    pub fn acknowledge(&mut self, ack_seq: u64) {
        while self.pending.front().is_some_and(|e| e.seq <= ack_seq) {
            self.pending.pop_front();
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn pending(&self) -> Vec<Entry> {
        self.pending.iter().cloned().collect()
    }

    /// The pending entries for the reliable stream, after which they are no longer pending.
    pub fn take_for_stream(&mut self) -> Vec<Entry> {
        self.pending.drain(..).collect()
    }
}

/// The client's side of the entry acknowledgement: accepts each entry once and in order.
#[derive(Debug)]
pub struct EntryReceiver {
    next_seq: u64,
}

impl Default for EntryReceiver {
    fn default() -> Self {
        EntryReceiver { next_seq: 1 }
    }
}

impl EntryReceiver {
    /// The entries that follow the last accepted one without a gap.
    pub fn accept(&mut self, entries: Vec<Entry>) -> Vec<Entry> {
        let mut accepted = Vec::new();
        for e in entries {
            if e.seq == self.next_seq {
                self.next_seq += 1;
                accepted.push(e);
            }
        }
        accepted
    }

    /// The last entry up to which every entry was accepted, 0 for none.
    pub fn ack_seq(&self) -> u64 {
        self.next_seq - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders() -> Vec<RawOrder> {
        vec![
            RawOrder {
                subject: Some(412),
                target: RawTarget::Cell {
                    cell: CPos::new(40, 52),
                    subcell: 0,
                },
                ..RawOrder::new("Move")
            },
            RawOrder {
                subject: Some(7),
                target: RawTarget::Actor { id: 99, generation: 2 },
                queued: true,
                grouped_actors: Some(vec![7, 8, 9, 4000]),
                ..RawOrder::new("Attack")
            },
            RawOrder {
                subject: Some(3),
                target: RawTarget::FrozenActor {
                    player_actor_id: 2,
                    frozen_id: 17,
                },
                ..RawOrder::new("ForceAttack")
            },
            RawOrder {
                target: RawTarget::Pos {
                    pos: WPos::new(-1024, 2048, 0),
                    terrain_positions: Some(vec![WPos::new(1, 2, 3)]),
                },
                ..RawOrder::new("NukePowerInfoOrder")
            },
            RawOrder {
                target: RawTarget::Pos {
                    pos: WPos::new(5, 6, 7),
                    terrain_positions: None,
                },
                ..RawOrder::new("Custom.Order")
            },
            RawOrder {
                subject: Some(crate::order::NO_ACTOR),
                target_string: Some("e1".into()),
                extra_actors: Some(Vec::new()),
                extra_location: CPos::with_layer(-3, 4095, 2),
                extra_data: u32::MAX,
                ..RawOrder::new("StartProduction")
            },
            RawOrder::handshake("HandshakeResponse", "yaml"),
        ]
    }

    #[test]
    fn varints_round_trip() {
        let mut w = Writer::default();
        let unsigned = [0, 1, 127, 128, 300, u32::MAX as u64, u64::MAX];
        let signed = [0, -1, 1, -64, 64, i32::MIN as i64, i64::MIN, i64::MAX];
        for v in unsigned {
            w.uvar(v);
        }
        for v in signed {
            w.ivar(v);
        }
        let mut r = Reader::new(&w.data);
        for v in unsigned {
            assert_eq!(r.uvar().unwrap(), v);
        }
        for v in signed {
            assert_eq!(r.ivar().unwrap(), v);
        }
        assert!(Reader::new(&[0xff; 11]).uvar().is_err());
    }

    #[test]
    fn orders_round_trip_and_are_smaller() {
        for o in orders() {
            let mut w = Writer::default();
            write_order(&mut w, &o);
            assert_eq!(read_order(&mut Reader::new(&w.data)).unwrap(), o);
        }
        let mut w = Writer::default();
        write_order(&mut w, &orders()[0]);
        assert_eq!(w.data.len(), 10);
        assert_eq!(orders()[0].serialize().len(), 18);
    }

    #[test]
    fn order_flags_must_match_the_fields() {
        let mut w = Writer::default();
        w.uvar(1);
        w.uvar(fields::EXTRA_DATA as u64);
        w.uvar(0);
        assert!(read_order(&mut Reader::new(&w.data)).is_err());
    }

    #[test]
    fn payloads_reproduce_the_frame_data() {
        let canonical = order_data(&orders());
        assert!(matches!(Payload::from_frame(3, 10, &canonical), Payload::Orders(_)));
        let mut odd = RawOrder::new("Stop").serialize();
        let flags_at = odd.len() - 2;
        odd[flags_at..].copy_from_slice(&(fields::EXTRA_DATA).to_le_bytes());
        odd.extend_from_slice(&0u32.to_le_bytes());
        let sync = sync_data(-5, 3);
        let disconnect = Payload::Disconnect { client_id: 4 }.frame_data();
        for (from, data) in [(3, canonical), (3, odd.clone()), (3, sync), (0, disconnect), (3, vec![0x10, 1])] {
            assert_eq!(Payload::from_frame(from, 10, &data).frame_data(), data);
        }
        assert!(matches!(Payload::from_frame(3, 10, &odd), Payload::Raw(_)));
        assert!(matches!(Payload::from_frame(0, 10, &sync_data(1, 2)), Payload::Sync { .. }));
    }

    #[test]
    fn batches_round_trip() {
        let client = ClientBatch {
            ack_seq: 300,
            first: true,
            ticks: vec![
                Tick {
                    frame: 1000,
                    orders: orders(),
                    syncs: vec![SyncReport {
                        frame: 999,
                        sync_hash: -7,
                        defeat_state: 1 << 40,
                    }],
                },
                Tick {
                    frame: 1001,
                    orders: Vec::new(),
                    syncs: Vec::new(),
                },
            ],
        };
        assert_eq!(ClientBatch::decode(&client.encode()).unwrap(), client);
        let server = ServerBatch {
            ack_tick: 1001,
            order_latency: 2,
            entries: vec![
                Entry {
                    seq: 5,
                    from: 2,
                    frame: 1003,
                    payload: Payload::Orders(orders()),
                },
                Entry {
                    seq: 9,
                    from: 0,
                    frame: 1001,
                    payload: Payload::Disconnect { client_id: 3 },
                },
                Entry {
                    seq: 10,
                    from: 4,
                    frame: 1002,
                    payload: Payload::Raw(vec![1, 2, 3]),
                },
            ],
        };
        assert_eq!(ServerBatch::decode(&server.encode()).unwrap(), server);
    }

    #[test]
    fn an_empty_tick_takes_a_few_bytes() {
        let batch = ClientBatch {
            ack_seq: 20,
            first: false,
            ticks: vec![Tick {
                frame: 5000,
                orders: Vec::new(),
                syncs: Vec::new(),
            }],
        };
        assert_eq!(batch.encode().len(), 8);
    }

    #[test]
    fn malformed_batches_are_rejected() {
        let encoded = ServerBatch {
            ack_tick: 3,
            order_latency: 1,
            entries: vec![Entry {
                seq: 1,
                from: 1,
                frame: 4,
                payload: Payload::Orders(orders()),
            }],
        }
        .encode();
        for n in 0..encoded.len() {
            assert!(ServerBatch::decode(&encoded[..n]).is_err());
        }
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(ServerBatch::decode(&trailing).is_err());
        assert!(ClientBatch::decode(&encoded).is_err());
        assert!(ClientBatch::decode(&[CLIENT_BATCH, 0, 0, 2, 0xff, 0xff, 0xff, 0xff, 0x0f]).is_err());
    }

    #[test]
    fn pings_and_pongs_round_trip() {
        let ping = ServerDatagram::Ping { timestamp: 123_456 };
        assert_eq!(ping.encode(), [PING, 0xC0, 0xC4, 0x07]);
        assert_eq!(ServerDatagram::decode(&ping.encode()).unwrap(), ping);
        let pong = ClientDatagram::Pong {
            timestamp: 123_456,
            queue_length: 3,
        };
        assert_eq!(ClientDatagram::decode(&pong.encode()).unwrap(), pong);
        assert!(ClientDatagram::decode(&[PONG, 1, 0x80, 0x02]).is_err());
        assert!(ClientDatagram::decode(&[PONG, 1]).is_err());
        assert!(ClientDatagram::decode(&[PONG, 1, 0, 0]).is_err());
        assert!(ServerDatagram::decode(&[PING]).is_err());
        assert!(ClientDatagram::decode(&ping.encode()).is_err());
        assert!(ServerDatagram::decode(&pong.encode()).is_err());
        let batch = ClientBatch {
            ack_seq: 2,
            first: true,
            ticks: vec![tick(5)],
        };
        assert_eq!(ClientDatagram::decode(&batch.encode()).unwrap(), ClientDatagram::Batch(batch));
    }

    fn tick(frame: i32) -> Tick {
        Tick {
            frame,
            orders: vec![RawOrder::new("Stop")],
            syncs: Vec::new(),
        }
    }

    #[test]
    fn lost_and_reordered_client_batches_deliver_each_tick_once() {
        let mut sender = TickSender::default();
        let mut receiver = TickReceiver::default();
        sender.push(tick(5));
        let lost = sender.batch(0);
        sender.push(tick(6));
        let late = sender.batch(0);
        sender.push(tick(7));
        let arrives = sender.batch(0);
        assert_eq!(lost.ticks.len(), 1);
        assert!(arrives.first);
        let frames = |ticks: Vec<Tick>| ticks.iter().map(|t| t.frame).collect::<Vec<_>>();
        assert_eq!(frames(receiver.accept(arrives)), [5, 6, 7]);
        assert!(receiver.accept(late).is_empty());
        assert_eq!(sender.acknowledge(receiver.last()), [5, 6, 7]);
        assert!(sender.acknowledge(6).is_empty());
        sender.push(tick(8));
        let batch = sender.batch(0);
        assert!(!batch.first);
        assert_eq!(frames(receiver.accept(batch)), [8]);
    }

    #[test]
    fn ticks_on_the_stream_keep_their_order() {
        let mut sender = TickSender::default();
        let mut receiver = TickReceiver::default();
        sender.push(tick(1));
        sender.push(tick(2));
        let stream = sender.take_for_stream(0);
        sender.push(tick(3));
        let datagram = sender.batch(0);
        assert!(!datagram.first);
        assert!(receiver.accept(datagram.clone()).is_empty());
        assert_eq!(receiver.accept(stream).len(), 2);
        assert_eq!(receiver.accept(datagram).len(), 1);
        assert_eq!(sender.acknowledge(3), [1, 2, 3]);
        assert!(!sender.has_pending());
    }

    #[test]
    fn a_receiver_waits_for_the_first_tick() {
        let mut receiver = TickReceiver::default();
        let batch = ClientBatch {
            ack_seq: 0,
            first: false,
            ticks: vec![tick(4)],
        };
        assert!(receiver.accept(batch).is_empty());
        assert_eq!(receiver.last(), 0);
    }

    #[test]
    fn entries_arrive_once_and_in_order() {
        let mut sender = EntrySender::default();
        let mut receiver = EntryReceiver::default();
        for frame in 1..=3 {
            sender.push(2, frame, Payload::Orders(Vec::new()));
        }
        let first = sender.pending();
        sender.push(2, 4, Payload::Orders(Vec::new()));
        let stream = sender.take_for_stream();
        sender.push(2, 5, Payload::Orders(Vec::new()));
        let datagram = sender.pending();
        assert!(receiver.accept(datagram.clone()).is_empty());
        assert_eq!(receiver.accept(first).len(), 3);
        assert_eq!(receiver.accept(stream).len(), 1);
        assert_eq!(receiver.accept(datagram).len(), 1);
        assert_eq!(receiver.ack_seq(), 5);
        sender.acknowledge(receiver.ack_seq());
        assert!(!sender.has_pending());
    }
}
