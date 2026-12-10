// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The WebTransport sessions of a browser build (`docs/webtransport-protocol.md`), with the API of the native
//! module. Sessions fail until the browser transport is in place.

use std::net::SocketAddr;
use std::time::Duration;

use crate::stream::PipeEnd;

/// The path of the sessions for asset downloads. Sessions on any other path carry the game protocol.
pub const ASSET_PATH: &str = "/assets";

/// Sends the datagrams of a session.
#[derive(Clone)]
pub struct DatagramLink;

impl DatagramLink {
    /// Sends `data`; false if the session is closed or `data` is larger than [`DatagramLink::max_size`].
    pub fn send(&self, _data: Vec<u8>) -> bool {
        false
    }

    /// The largest datagram the session can send now, 0 if it cannot send datagrams.
    pub fn max_size(&self) -> usize {
        0
    }

    /// The estimated round trip time of the session.
    pub fn rtt(&self) -> Duration {
        Duration::ZERO
    }
}

/// An established session: the OpenRA byte stream, the sender of datagrams and the address of the peer.
pub struct Session {
    pub stream: PipeEnd,
    pub datagrams: DatagramLink,
    pub remote: SocketAddr,
}

/// Connects to the server at `host` and `port`; not available yet in a browser.
pub fn connect(
    host: &str,
    port: u16,
    _certificate_hash: Option<&str>,
    _timeout: Duration,
    _on_datagram: impl Fn(Vec<u8>) + Send + 'static,
) -> Result<Session, String> {
    Err(format!(
        "no WebTransport session with {host}:{port}: not available in this build yet"
    ))
}
