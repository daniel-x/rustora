# WebTransport protocol

rustora servers accept a second transport besides the OpenRA TCP protocol: WebTransport (HTTP/3 over QUIC). Browser
clients can use it, as well as native clients. In a game, the orders travel as compact datagrams over an unreliable
channel. Each message repeats what the other side has not acknowledged yet. The pings travel as datagrams after the
handshake, in the lobby and in the game. OpenRA has no such protocol. Its TCP protocol stays as it is, and TCP and
WebTransport clients play in the same game.

The code is `crates/rustora-net/src/compact.rs` (messages), `crates/rustora-net/src/webtransport.rs` (sessions),
`crates/rustora-server-core/src/datagrams.rs` (server side) and `crates/rustora-launch/src/net_client.rs` (native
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

## Session

- URL: `https://<host>:<port>/`. The server accepts sessions from any origin, so pages from other sites can connect.
- Certificate: the server presents a self-signed ECDSA P-256 certificate valid for 13 days and replaces it after 12
  days. Clients pin it by its SHA-256 hash: the 64 hex digits of `WebTransportCertificateHash`, or in a browser
  `serverCertificateHashes: [{algorithm: "sha-256", value: <32 bytes>}]`. A server started with
  `--web-transport-certificate <pem> --web-transport-key <pem>` presents that certificate instead, which a
  certificate authority signed; then `WebTransportCertificateHash` is empty and clients check the certificate
  against the host name. The server checks the files every 10 minutes and loads them again when they changed; running
  sessions keep their connection.
- The client opens one bidirectional stream within 10 s. The stream carries the OpenRA TCP protocol byte for byte:
  the server sends the handshake protocol version (int32, 7) and the client index (int32). After that each side
  sends frames:
  - server to client: `length:int32, client:int32, frame:int32, data`, where `length` counts frame and data;
  - client to server: `length:int32, frame:int32, data`.

  Handshake, lobby, chat and all frame 0 orders always use the stream, and the pings never do. A client that never
  sends a batch datagram plays its whole game over the stream, like a TCP client.

## Asset downloads

A server started with `--asset-proxy` lets web clients download the game content, which they cannot fetch from the
mirrors themselves, because the mirrors do not allow other origins. The server passes the bytes through and keeps
each file in memory, never on disk: clients that ask for a file during its first download follow that download, and
later clients get the file from memory. A failed download leaves the memory. The code is `crates/rustora-server/src/asset_proxy.rs`, the whitelist `crates/rustora-net/src/assets.rs`.

- URL: `https://<host>:<port>/assets`, same port and certificate as the game sessions. Every server accepts it; one
  without `--asset-proxy` serves only its own maps (see below) and denies other requests.
- The client opens one bidirectional stream per download, writes the URL of the file as UTF-8 (at most 1024 bytes)
  and finishes its side within 10 s.
- The server answers with `status:u8, length:u64` and, for status 0, `length` bytes of the file:
  - 0: ok; `length` is the size of the file;
  - 1: denied, the URL is not on the whitelist;
  - 2: busy, the client's address already has a download running, or the server runs 10;
  - 3: the upstream server failed, redirected off the whitelist or announced another size;
  - 4: not found, the server knows none of the requested maps and passes no map requests on.
- A response shorter than `length` means that the download broke off. Clients check the SHA1 of `downloads.yaml`.
- Whitelist, matched exactly: the mirrors of `ra-quickinstall.zip` and `cnc-packages.zip` from the `downloads.yaml`
  files of `ra-content` and `cnc-content`, and the OpenRA source archive of `ASSETS.md`
  (`https://github.com/OpenRA/OpenRA/archive/refs/tags/release-20250330.zip`). The server follows at most 3
  redirects, each only to a URL of the whitelist; `https://codeload.github.com/OpenRA/OpenRA/zip/refs/tags/release-20250330`
  is on it only as a redirect target.
- Map repository: map queries `https://resource.openra.net/map/hash/<uid>,<uid>/yaml` (at most 50 maps) and map
  downloads `https://resource.openra.net/map/<uid>`, where a uid is 40 lower case hex digits. Redirects must stay on
  these URLs. The answer goes to memory first, at most 16 MB, since it may come without a length, and does not stay
  there. Browsers fetch these URLs directly, since the repository allows other sites, and ask a server only when
  that fails.
- Maps of the server: every server answers map queries and map downloads of the map repository's URLs from its own
  maps. A query gets the details of the maps the server knows, in the format of the map repository with the fields
  that `MapPreview.UpdateRemoteSearch` reads; a download gets the server's `.oramap` file, at most 16 MB and 10 at a
  time per process. When the server knows none of the requested maps, a server with `--asset-proxy` passes the
  request on to the map repository, and others answer status 4. The code is `crates/rustora-server/src/map_files.rs`.
- Clients connected to a server that offers WebTransport send their map queries and map downloads to that server
  first: the desktop client uses the port and certificate hash of the server's offer, a web client the address it
  joined. When the server fails, e.g. a server that serves no maps, and without such a server, e.g. on an OpenRA
  server, in the server list or in the replay browser, they ask the map repository.
- A session ends after 30 s without a running download. A download whose client takes no data for 30 s gets reset.
  Downloads break off when the Server object ends, which an independent server does after each game.

## Relay

A server started with `--relay` lets web clients join game servers that browsers cannot reach, e.g. OpenRA servers,
which only speak TCP. The code is `crates/rustora-server/src/relay.rs`.

- URL: `https://<host>:<port>/relay/<ip>:<port>`, same port and certificate as the game sessions, where `<ip>:<port>`
  is the game server's address as the master server lists it (IPv6 in brackets).
- The server relays only to a public address that the master server's list for its own mod and version has. It
  fetches the list at most every 10 s and uses it for up to 60 s. It relays at most 4 sessions per client address and
  200 in all.
- The server answers the session request with 403 when it does not relay to the address, 429 when there are too
  many relays and 404 when the game server does not accept the TCP connection within 5 s. Otherwise it accepts the
  session, and the client opens one bidirectional stream within 10 s.
- The relay translates the session to the game server's TCP protocol. Toward the client it acts like a rustora
  server with this protocol, toward the game server like a TCP client:
  - The game server's pings become ping datagrams, and the client's pongs become ping answers on TCP with the
    timestamp and queue length of the pong.
  - The ticks of the client's batches become order and sync frames on TCP, each tick once and in order. The relay
    acknowledges a tick when the game server's `Ack` for its order frame arrives, with the order latency
    `Ack frame - tick`. Order frames that the client sent over the stream get their `Ack` over the stream.
  - After the client's first batch, the marker goes over the stream, and the game server's frames with a frame number
    other than 0 become batch entries, except the `Ack`s.
  - Everything else passes through the stream unchanged.
  - The relay forwards what arrives at once: it handles all input that is there, then sends one batch, without
    waiting for further frames. Repeats follow the rules of the server above.
- When either side ends, the relay ends the other.
- Relay sessions belong to the server process. An independent server keeps its WebTransport endpoint open from one
  game to the next, so relayed games keep running when the server's own game ends.
- The game server sees the relay's address as the client's address.
- The browser client sends map queries and downloads of a relayed game to the map repository.

## Pings

The server pings each client once a second to measure its latency, like an OpenRA server. On TCP the pings use the
stream: the server sends a frame 0 packet with the data `0x20, timestamp:int64` and the client answers with a frame 0
packet with the data `0x20, timestamp:int64, queue length:byte`.

On a WebTransport session the server sends no pings on the stream. Once it has accepted the client's
`HandshakeResponse`, it sends a ping datagram at once and then every second, in the lobby and in the game, and the
client answers each one with a pong datagram:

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
- A pong before the server accepted the handshake, or a malformed one, is a protocol error.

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
  change nothing. The first tick of a client needs flag bit 0. A batch split into several datagrams sets it only in
  the datagram with that tick.

### Server batch

```
kind       byte    5 (kind 2 is not valid; it was the server batch of an earlier format)
ack_tick   zigzag  the last tick the server accepted from this client, 0 for none
latency    varint  the order latency: the orders of tick t execute at frame t + latency
count      varint  entries, with consecutive sequence numbers
first_seq  varint  the sequence number of the first entry, at least 1; only if count > 0
entries    count times:
             head   byte    bits 0 to 2: kind; bit 3: explicit frame; bits 4 to 7: sender
             from   varint  the client index of the frame, only if the sender bits are 15; else the sender bits are
                            the client index, 0 for the server
             frame  zigzag  only if bit 3: the frame minus the predicted frame, not 0
             data   by kind:
                      0 orders, none: nothing
                      1 orders: orders, at least one
                      2 sync: sync hash (int32), defeat state (varint)
                      3 sync, repeated: nothing; the sync hash and defeat state of the previous sync entry with the
                        same frame in this batch, which must exist
                      4 disconnect: client index (varint)
                      5 raw: length (varint) and the OpenRA frame data as it is
```

- Kinds 0 and 1 are order entries, kinds 2 and 3 sync entries, kinds 4 and 5 other entries. The predicted frame of an
  entry is the frame of the previous entry of the same sender and class in this batch plus one; without one, the
  frame of the previous entry of the same class; without one, the frame of the previous entry; without one, 0.
  Each client sends one order frame and one sync frame per net frame, so after the first entries of a batch, most
  frames need no explicit frame.
- Each batch is read on its own: the predictions start anew in each datagram and stream packet.
- In a game of 8 clients without orders and desyncs, the 14 entries of a net frame take 19 bytes: 7 order entries of
  1 byte, the first sync entry with 6 bytes and 6 repeated sync entries of 1 byte. The first net frame of a batch
  takes a few bytes more for its explicit frames.
- For each newly acknowledged tick `t` the client executes its own orders of `t` at frame `t + latency`, like after
  an OpenRA `Ack` frame.
- The server numbers the entries for each client and repeats in each batch all entries the client has not
  acknowledged. The client accepts only the next entry after the last accepted one.
- An entry is the frame an OpenRA server would send over TCP. A frame that the compact kinds would not reproduce
  byte for byte travels as raw.

### When the server sends

- The server sends a client a batch when all clients in the game have sent their orders for a further frame. The
  client can execute a frame only when it has the orders of all clients for it and the acknowledgement of its own
  tick, and both are complete at that moment, so the client gets one batch per net frame without waiting longer.
- New entries and acknowledgements wait at most two net frames (80 ms at normal speed) for that, so a client that
  stops sending delays the frames of the others only by that much.
- Entries that a batch carried get repeated after 1.25 round trip times, at least 30 ms, until the client
  acknowledges them. After a lost datagram, the batch of the next net frame repeats its entries in most cases.
- When a client batch repeats only ticks that the last server batch acknowledged, the client missed that batch, and
  the server answers at once.

### Repeats and size

- The client repeats its batch when the server has not acknowledged its ticks after 1.25 round trip times, at least
  30 ms. It also sends a batch without ticks when it has accepted entries that it has not acknowledged yet.
- A batch that does not fit into a datagram goes as several datagrams of at most the session's datagram size, the
  oldest ticks or entries first, at most 4 per batch; the rest waits for the next batch. A receiver accepts the
  datagrams in order like separate batches; after a lost one, it discards the following ones until the repeat.
- A tick or entry that alone does not fit into a datagram goes over the stream in a frame 0 packet with the data
  `0xC4, batch`, together with all unacknowledged ticks or entries before it. These then count as sent; the ones after
  it stay for datagrams.
- rustora limits the QUIC send queue for datagrams to 8 KiB, room for one batch of 4 datagrams. Beyond that QUIC
  drops the oldest queued datagrams, whose data newer batches repeat, so a congested path does not delay the newest
  batch behind old ones.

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
