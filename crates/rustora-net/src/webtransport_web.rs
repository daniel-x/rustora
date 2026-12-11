// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The WebTransport sessions of a browser build (`docs/webtransport-protocol.md`). The page opens them for the
//! client through [`set_page`]; [`connect`] of the native API, which blocks, is not available.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use crate::stream::{ByteStream, PipeEnd};

/// What happens to a session that the page opened.
pub enum Event {
    /// Bytes of the stream from the server.
    Data(Vec<u8>),
    Datagram(Vec<u8>),
    /// The session ended, with the reason.
    Closed(String),
}

/// The WebTransport sessions of the page, by an id that the page hands out.
pub trait Page {
    /// Opens a session to `url`, with a bidirectional stream, and reports its events.
    fn open(&self, url: &str, certificate_hash: Option<&str>, events: Box<dyn FnMut(Event)>) -> u32;
    fn send(&self, session: u32, data: &[u8]);
    /// Sends a datagram; false if the session cannot send it now.
    fn send_datagram(&self, session: u32, data: &[u8]) -> bool;
    fn max_datagram_size(&self, session: u32) -> usize;
    fn close(&self, session: u32);
}

thread_local! {
    static PAGE: RefCell<Option<Rc<dyn Page>>> = const { RefCell::new(None) };
}

/// Sets how the page opens WebTransport sessions.
pub fn set_page(page: Rc<dyn Page>) {
    PAGE.with_borrow_mut(|p| *p = Some(page));
}

fn page() -> Option<Rc<dyn Page>> {
    PAGE.with_borrow(Clone::clone)
}

/// Opens a game session with the server at `host` and `port` (the URL `https://host:port/`). Returns `None` if the
/// page offers no sessions.
pub fn open(host: &str, port: u16, certificate_hash: Option<&str>, events: Box<dyn FnMut(Event)>) -> Option<(PageStream, DatagramLink)> {
    open_path(host, port, "/", certificate_hash, events)
}

/// Opens a relay session with the server at `host` and `port` for the game server at `target` (`host:port`) on
/// [`RELAY_PATH`]. The relay translates the session to the game server's TCP protocol. Returns `None` if the page
/// offers no sessions.
pub fn open_relay(host: &str, port: u16, target: &str, events: Box<dyn FnMut(Event)>) -> Option<(PageStream, DatagramLink)> {
    open_path(host, port, &format!("{RELAY_PATH}{target}"), None, events)
}

fn open_path(
    host: &str,
    port: u16,
    path: &str,
    certificate_hash: Option<&str>,
    events: Box<dyn FnMut(Event)>,
) -> Option<(PageStream, DatagramLink)> {
    let page = page()?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let session = page.open(&format!("https://{host}:{port}{path}"), certificate_hash, events);
    Some((PageStream { session }, DatagramLink { session: Some(session) }))
}

/// The sending side of the stream of a page session. Its bytes arrive as [`Event::Data`], so reads find nothing.
pub struct PageStream {
    session: u32,
}

impl Read for PageStream {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::WouldBlock.into())
    }
}

impl Write for PageStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let page = page().ok_or(std::io::ErrorKind::NotConnected)?;
        page.send(self.session, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl ByteStream for PageStream {
    fn try_clone_stream(&self) -> std::io::Result<Box<dyn ByteStream>> {
        Ok(Box::new(PageStream { session: self.session }))
    }

    fn shutdown_stream(&self) {
        if let Some(page) = page() {
            page.close(self.session);
        }
    }
}

/// The hosts of servers that a browser can join: rustora servers with WebTransport and a certificate that browsers
/// trust. The master server does not tell which servers have them.
pub const BROWSER_REACHABLE_HOSTS: &[&str] = &["91.99.233.204"];

/// Whether a browser can join the server at `address` (`host:port`).
pub fn browser_reachable(address: &str) -> bool {
    address
        .rsplit_once(':')
        .is_some_and(|(host, _)| BROWSER_REACHABLE_HOSTS.contains(&host))
}

/// The servers (`host:port`) that relay the game protocol to game servers that a browser cannot reach, tried in order.
/// They relay only to servers that the master server lists.
pub const RELAY_SERVERS: &[&str] = &["91.99.233.204:443"];

/// The path prefix of relay sessions: `/relay/<host>:<port>`.
pub const RELAY_PATH: &str = "/relay/";

/// The path of the sessions for asset downloads. Sessions on any other path carry the game protocol.
pub const ASSET_PATH: &str = "/assets";

/// Sends the datagrams of a session.
#[derive(Clone)]
pub struct DatagramLink {
    session: Option<u32>,
}

impl DatagramLink {
    /// Sends `data`; false if the session is closed or `data` is larger than [`DatagramLink::max_size`].
    pub fn send(&self, data: Vec<u8>) -> bool {
        self.session.zip(page()).is_some_and(|(s, page)| page.send_datagram(s, &data))
    }

    /// The largest datagram the session can send now, 0 if it cannot send datagrams.
    pub fn max_size(&self) -> usize {
        self.session.zip(page()).map_or(0, |(s, page)| page.max_datagram_size(s))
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

/// Connects to the server at `host` and `port`; a browser opens sessions with [`open`] instead.
pub fn connect(
    host: &str,
    port: u16,
    _certificate_hash: Option<&str>,
    _timeout: Duration,
    _on_datagram: impl Fn(Vec<u8>) + Send + 'static,
) -> Result<Session, String> {
    Err(format!("no blocking WebTransport session with {host}:{port} in a browser"))
}
