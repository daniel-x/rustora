# WebTransport protocol

rustora servers accept a second transport besides the OpenRA TCP protocol: WebTransport (HTTP/3 over QUIC). Browser
clients can use it, as well as native clients. In a game, the orders travel as compact datagrams over an unreliable
channel. Each message repeats what the other side has not acknowledged yet. The pings travel as datagrams from the
handshake on, in the lobby and in the game. OpenRA has no such protocol. Its TCP
protocol stays as it is, and TCP and WebTransport clients play in the same game.

The code is `crates/rustora-net/src/compact.rs` (messages), `crates/rustora-net/src/webtransport.rs` (sessions),
`crates/rustora-server/src/datagrams.rs` (server side) and `crates/rustora-launch/src/net_client.rs` (native
client). Integers are little endian unless this document says varint.

## Compatibility

- A rustora server with WebTransport adds three fields to the `Handshake` node of its `HandshakeRequest` on TCP
  connections: `WebTransportPort` (the UDP port, the same number as the TCP port), `WebTransportProtocol` (the
  version of this document, now 1) and `WebTransportCertificateHash`. OpenRA clients and older rustora clients
  ignore unknown fields.
- A rustora client that gets the fields opens a WebTransport session, closes the TCP connection and starts over on
  the session. If the session fails within 3 s, the client stays on TCP. Without the fields (an OpenRA server or an
  older rustora server) the client stays on TCP.
- The `HandshakeRequest` on a WebTransport session has no WebTransport fields.
- The client's `HandshakeResponse` on the session may list extensions of this protocol, comma separated, in the field
  `WebTransportExtensions` of its `Handshake` node. The server uses an extension only for a client that lists it,
  and servers that do not know the field ignore it. Extensions:
  - `Pings`: pings as datagrams (see [Pings](#pings)).

## Session

- URL: `https://<host>:<port>/`. The server accepts sessions from any origin, so pages from other sites can connect.
- Certificate: the server presents a self-signed ECDSA P-256 certificate valid for 13 days and replaces it after 12
  days. Clients pin it by its SHA-256 hash: the 64 hex digits of `WebTransportCertificateHash`, or in a browser
  `serverCertificateHashes: [{algorithm: "sha-256", value: <32 bytes>}]`. A server started with
  `--web-transport-certificate <pem> --web-transport-key <pem>` presents that certificate instead, which a
  certificate authority signed; then `WebTransportCertificateHash` is empty and clients check the certificate
  against the host name.
- The client opens one bidirectional stream within 10 s. The stream carries the OpenRA TCP protocol byte for byte:
  the server sends the handshake protocol version (int32, 7) and the client index (int32). After that each side
  sends frames:
  - server to client: `length:int32, client:int32, frame:int32, data`, where `length` counts frame and data;
  - client to server: `length:int32, frame:int32, data`.

  Handshake, lobby, chat and all frame 0 orders always use the stream, and the pings do unless the client has the
  extension `Pings`. A client that never sends a datagram plays its whole game over the stream, like a TCP client.

## Pings

The server pings each client once a second to measure its latency, like an OpenRA server. Without the extension
`Pings`, the pings use the stream as in OpenRA: the server sends a frame 0 packet with the data `0x20, timestamp:int64`
and the client answers with a frame 0 packet with the data `0x20, timestamp:int64, queue length:byte`.

With the extension, the server sends no more pings on the stream once it has read the client's `HandshakeResponse`.
It sends a ping datagram instead, also in the lobby, and the client answers each one with a pong datagram:

```
ping      byte    3
timestamp varint  the server's clock in milliseconds

pong      byte    4
timestamp varint  the timestamp of the ping
queue     varint  the order queue length of OpenRA's ping answer, 0 to 255; rustora clients send 0
```

- The server measures the round trip from its clock when the pong arrives, averages the last 15 round trips and
  derives the connection quality from them, like for pings on the stream. A lost ping or pong only misses a sample.
- The client answers on the thread that runs the game, as OpenRA does, so that slow world ticks show in the latency.
- A pong from a client without the extension, or a malformed one, is a protocol error.

## Datagrams in a game

A client may send its first batch once the game started (`StartGame`). From the first batch on:

- The client sends each net frame's orders as a tick of a client batch, never as an order frame on the stream. The
  server drops a client that sends order frames with a frame number other than 0 after the switch.
- The server sends every frame with a frame number other than 0 for the client as an entry of a server batch. Frames
  it sent over the stream before the switch stay there. A marker on the stream, an empty server batch, separates
  the two: the client accepts entries only after it has read the marker.

### Client batch

```
kind      byte    1
ack_seq   varint  the last entry sequence number up to which the client received every entry, 0 for none
flags     varint  bit 0: the first tick is the first tick the client sends at all
frame     zigzag  the frame of the first tick
count     varint  ticks, with the frames frame, frame + 1, ...
ticks     count times: orders, then
            syncs   varint  sync packets, each: frame offset from the tick (zigzag), sync hash (int32),
                            defeat state (varint)
```

- A tick holds the orders of one net frame, also when there are none, and the sync packets that the client queued
  since the previous tick.
- The client repeats in each batch all ticks that the server has not acknowledged, together with new ones.
- The server accepts a tick once, and only the next tick after the last accepted one, so lost and reordered batches
  change nothing. The first tick of a client needs flag bit 0.

### Server batch

```
kind      byte    2
ack_tick  zigzag  the last tick the server accepted from this client, 0 for none
latency   varint  the order latency: the orders of tick t execute at frame t + latency
count     varint  entries, with increasing sequence numbers
entries   count times:
            seq      varint  step from the previous entry's number (the first from 0), at least 1
            from     varint  the client index of the frame, 0 for the server
            frame    zigzag  step from the previous entry's frame (the first from 0)
            payload  byte kind, then:
                       0 orders
                       1 sync: sync hash (int32), defeat state (varint)
                       2 disconnect: client index (varint)
                       3 raw: length (varint) and the OpenRA frame data as it is
```

- The server answers every client batch that has ticks, and acknowledges with `ack_tick` the last tick for which
  the client sent orders. For each newly acknowledged tick `t` the client executes its own orders of `t` at frame
  `t + latency`, like after an OpenRA `Ack` frame.
- The server numbers the entries for each client and repeats in each batch all entries the client has not
  acknowledged. The client accepts only the next entry after the last accepted one.
- An entry is the frame an OpenRA server would send over TCP. A frame that the compact kinds would not reproduce
  byte for byte travels as raw.

### Repeats and size

- Both sides repeat their batch when the other side has not answered after 1.25 round trip times, at least 30 ms.
  The client also sends a batch without ticks when it has accepted entries that it has not acknowledged yet.
- A batch that does not fit into a datagram goes over the stream in a frame 0 packet with the data
  `0xC4, batch`. It contains all unacknowledged ticks or entries, which then count as sent; datagrams carry only
  newer ones.

### Orders

```
name      varint  0: the name follows as a string; n: the name ORDER_NAMES[n - 1]
flags     varint  the OpenRA OrderFields bits, or 0x200 for a handshake order, which has only its target string
subject   varint                        if flags & 0x80
target    byte kind, then:              if flags & 0x01
            1 actor: id (varint), generation (zigzag)
            3 frozen actor: player actor id (varint), frozen id (varint)
            2 cell, if flags & 0x40: cell, subcell (byte)
            2 position, else: x, y, z (zigzag), terrain position count (zigzag, -1 for none), positions
target string                           if flags & 0x04
extra actors: count and ids (varints)   if flags & 0x02
extra location: cell                    if flags & 0x10
extra data (varint)                     if flags & 0x20
grouped actors: count and ids (varints) if flags & 0x100
```

`orders` is a count (varint) followed by the orders. A cell is x and y (zigzag) and the layer (byte). A string is
its UTF-8 length (varint) and the bytes. The flags must match the fields: a flag of an empty field is invalid.
`ORDER_NAMES` is the list in `compact.rs`. Its order is part of the protocol, and a new name needs a new version.

### Varints

A varint is unsigned LEB128 with at most 10 bytes. A zigzag value is a signed integer encoded as a varint of
`(v << 1) ^ (v >> 63)`, so 0, -1, 1, -2 become 0, 1, 2, 3.
