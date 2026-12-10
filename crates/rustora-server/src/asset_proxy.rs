// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora: the asset proxy of a server, which OpenRA does not have (`docs/webtransport-protocol.md`). Web clients
//! cannot download the game content from its mirrors, because the mirrors do not allow other sites. A server with
//! `--asset-proxy` downloads the files of a fixed whitelist for them and passes the bytes on without storing them.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rustora_net::webtransport::AssetResponse;

/// The response starts with a status byte and the content length (u64, little endian); only [`STATUS_OK`] has content.
pub const STATUS_OK: u8 = 0;
/// The request is not a URL of the whitelist.
pub const STATUS_DENIED: u8 = 1;
/// The client or the server already runs as many downloads as allowed.
pub const STATUS_BUSY: u8 = 2;
/// The upstream server failed, redirected to a URL off the whitelist or sent a file of another size.
pub const STATUS_UPSTREAM_FAILED: u8 = 3;

const MAX_DOWNLOADS: usize = 10;
const MAX_REDIRECTS: usize = 3;
const MAX_SIZE: u64 = 64 << 20;
const BUFFER: usize = 64 << 10;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the body of the largest file may take at most, at about 75 KB/s.
const BODY_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// A URL of the whitelist with the size of the file it serves, `None` for a URL that is only a redirect target.
#[derive(Clone, Debug)]
pub struct Source {
    pub url: String,
    pub size: Option<u64>,
}

const RA_QUICK_INSTALL: u64 = 13_502_031;
const CNC_PACKAGES: u64 = 7_911_636;
const OPENRA_RELEASE: u64 = 36_266_878;

/// The whitelist: the mirrors of the RA quick install and the C&C base files of `downloads.yaml`, and the OpenRA
/// release archive of `ASSETS.md`.
const WHITELIST: &[(&str, Option<u64>)] = &[
    ("https://openra.baxxster.no/openra/ra-quickinstall.zip", Some(RA_QUICK_INSTALL)),
    ("https://openra.ppmsite.com/ra-quickinstall.zip", Some(RA_QUICK_INSTALL)),
    (
        "https://republic.community/hosted/files/command-and-conquer/openra/ra-quickinstall.zip",
        Some(RA_QUICK_INSTALL),
    ),
    ("https://openra.0x47.net/ra-quickinstall.zip", Some(RA_QUICK_INSTALL)),
    ("https://openra.ppmsite.com/cnc-packages.zip", Some(CNC_PACKAGES)),
    ("https://srvdonate.ut.mephi.ru/openra/cnc-packages.zip", Some(CNC_PACKAGES)),
    ("https://openra.baxxster.no/openra/cnc-packages.zip", Some(CNC_PACKAGES)),
    ("https://openra.0x47.net/cnc-packages.zip", Some(CNC_PACKAGES)),
    (
        "https://republic.community/hosted/files/command-and-conquer/openra/cnc-packages.zip",
        Some(CNC_PACKAGES),
    ),
    (
        "https://github.com/OpenRA/OpenRA/archive/refs/tags/release-20250330.zip",
        Some(OPENRA_RELEASE),
    ),
    ("https://codeload.github.com/OpenRA/OpenRA/zip/refs/tags/release-20250330", None),
];

/// The proxy with its whitelist and the downloads that run.
pub struct AssetProxy {
    sources: Vec<Source>,
    agent: ureq::Agent,
    running: Mutex<HashSet<IpAddr>>,
}

/// A running download, which ends when it gets dropped.
struct Slot<'a> {
    proxy: &'a AssetProxy,
    ip: IpAddr,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.proxy.running.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.ip);
    }
}

impl AssetProxy {
    /// A proxy for `sources` instead of the whitelist.
    pub fn new(sources: Vec<Source>) -> AssetProxy {
        let agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(RESPONSE_TIMEOUT))
            .timeout_recv_response(Some(RESPONSE_TIMEOUT))
            .timeout_recv_body(Some(BODY_TIMEOUT))
            .build()
            .into();
        AssetProxy {
            sources,
            agent,
            running: Mutex::new(HashSet::new()),
        }
    }

    /// The proxy of the process for the whitelist, so its limits hold for all server instances.
    pub fn shared() -> &'static AssetProxy {
        static PROXY: OnceLock<AssetProxy> = OnceLock::new();
        PROXY.get_or_init(|| {
            let sources = WHITELIST.iter().map(|&(url, size)| Source { url: url.into(), size }).collect();
            AssetProxy::new(sources)
        })
    }

    fn source(&self, url: &str) -> Option<&Source> {
        self.sources.iter().find(|s| s.url == url)
    }

    fn reserve(&self, ip: IpAddr) -> Option<Slot<'_>> {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        (running.len() < MAX_DOWNLOADS && running.insert(ip)).then(|| Slot { proxy: self, ip })
    }

    /// Answers the request `url` of `remote` on `response` on a thread of its own.
    pub fn handle(&'static self, remote: SocketAddr, url: String, response: AssetResponse) {
        let spawned = std::thread::Builder::new()
            .name("Asset proxy".into())
            .spawn(move || self.serve(remote.ip(), &url, response));
        if let Err(e) = spawned {
            log::warn!(target: "server", "Asset proxy: no thread: {e}");
        }
    }

    /// Answers the request `url` of the client at `ip` on `response` and logs the result.
    pub fn serve(&self, ip: IpAddr, url: &str, mut response: impl Write) {
        let (result, bytes) = self.transfer(ip, url, &mut response);
        let shown: String = url.chars().take(200).filter(|c| !c.is_control()).collect();
        log::info!(target: "server", "Asset proxy: {shown}: {result}, {bytes} bytes");
    }

    fn transfer(&self, ip: IpAddr, url: &str, response: &mut impl Write) -> (String, u64) {
        let Some(size) = self.source(url).and_then(|s| s.size).filter(|&s| s <= MAX_SIZE) else {
            let _ = write_status(response, STATUS_DENIED, 0);
            return ("denied".into(), 0);
        };
        let Some(_slot) = self.reserve(ip) else {
            let _ = write_status(response, STATUS_BUSY, 0);
            return ("busy".into(), 0);
        };
        let mut body = match self.open(url, size) {
            Ok(body) => body,
            Err(e) => {
                let _ = write_status(response, STATUS_UPSTREAM_FAILED, 0);
                return (format!("upstream failed: {e}"), 0);
            }
        };
        if let Err(e) = write_status(response, STATUS_OK, size) {
            return (format!("client gone: {e}"), 0);
        }
        let mut buffer = vec![0u8; BUFFER];
        let mut sent = 0u64;
        while sent < size {
            let wanted = buffer.len().min((size - sent) as usize);
            let read = match body.read(&mut buffer[..wanted]) {
                Ok(0) => return (format!("upstream ended early at {sent} of {size}"), sent),
                Ok(n) => n,
                Err(e) => return (format!("upstream failed: {e}"), sent),
            };
            if let Err(e) = response.write_all(&buffer[..read]) {
                return (format!("client gone: {e}"), sent);
            }
            sent += read as u64;
        }
        ("ok".into(), sent)
    }

    /// The body of `url` with status 200, after at most [`MAX_REDIRECTS`] redirects to URLs of the whitelist.
    fn open(&self, url: &str, size: u64) -> Result<impl Read + use<>, String> {
        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let mut upstream = self.agent.get(&current).call().map_err(|e| e.to_string())?;
            let status = upstream.status().as_u16();
            if status == 200 {
                let length = upstream.body().content_length();
                if length.is_some_and(|l| l != size) {
                    return Err(format!("size {} instead of {size}", length.unwrap_or(0)));
                }
                return Ok(upstream.into_body().into_with_config().limit(size).reader());
            }
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Err(format!("status {status}"));
            }
            let location = upstream
                .headers_mut()
                .get("location")
                .and_then(|l| l.to_str().ok())
                .unwrap_or_default()
                .to_string();
            if self.source(&location).is_none() {
                return Err("redirect off the whitelist".into());
            }
            current = location;
        }
        Err("too many redirects".into())
    }
}

fn write_status(response: &mut impl Write, status: u8, size: u64) -> std::io::Result<()> {
    let mut head = [0u8; 9];
    head[0] = status;
    head[1..].copy_from_slice(&size.to_le_bytes());
    response.write_all(&head)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustora_net::webtransport;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A local HTTP server that answers each request by its path: `/file` with `size` bytes of 7, `/redirect` and
    /// `/away` with redirects, everything else with 404.
    fn upstream(size: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let host = base.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut line = String::new();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                reader.read_line(&mut line).unwrap();
                while reader.read_line(&mut String::new()).unwrap() > 2 {}
                let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                let head = match path.as_str() {
                    "/file" => format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n"),
                    "/redirect" => format!("HTTP/1.1 302 Found\r\nLocation: {host}/file\r\nContent-Length: 0\r\n"),
                    "/loop" => format!("HTTP/1.1 302 Found\r\nLocation: {host}/loop\r\nContent-Length: 0\r\n"),
                    "/away" => "HTTP/1.1 302 Found\r\nLocation: http://example.com/\r\nContent-Length: 0\r\n".into(),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n".into(),
                };
                let _ = stream.write_all(format!("{head}Connection: close\r\n\r\n").as_bytes());
                if path == "/file" {
                    let _ = stream.write_all(&vec![7u8; size]);
                }
            }
        });
        base
    }

    fn proxy(base: &str, entries: &[(&str, Option<u64>)]) -> AssetProxy {
        let sources = entries
            .iter()
            .map(|&(path, size)| Source {
                url: format!("{base}{path}"),
                size,
            })
            .collect();
        AssetProxy::new(sources)
    }

    fn request(proxy: &AssetProxy, url: &str) -> (u8, u64, Vec<u8>) {
        let mut response = Vec::new();
        proxy.serve(IpAddr::from([10, 0, 0, 1]), url, &mut response);
        let size = u64::from_le_bytes(response[1..9].try_into().unwrap());
        (response[0], size, response[9..].to_vec())
    }

    #[test]
    fn the_whitelist_holds_only_https_urls_without_queries() {
        let proxy = AssetProxy::shared();
        assert!(proxy.sources.iter().all(|s| s.url.starts_with("https://") && !s.url.contains('?')));
        assert!(proxy.sources.iter().filter_map(|s| s.size).all(|s| s <= MAX_SIZE));
    }

    #[test]
    fn whitelisted_files_pass_through() {
        let base = upstream(100_000);
        let proxy = proxy(&base, &[("/file", Some(100_000))]);
        let (status, size, body) = request(&proxy, &format!("{base}/file"));
        assert_eq!((status, size, body.len()), (STATUS_OK, 100_000, 100_000));
        assert!(body.iter().all(|&b| b == 7));
    }

    #[test]
    fn other_urls_get_denied() {
        let base = upstream(10);
        let proxy = proxy(&base, &[("/file", Some(10)), ("/target", None)]);
        for url in [
            format!("{base}/file?x"),
            format!("{base}/other"),
            format!("{base}/target"),
            "file".into(),
        ] {
            assert_eq!(request(&proxy, &url), (STATUS_DENIED, 0, vec![]), "{url}");
        }
    }

    #[test]
    fn redirects_stay_on_the_whitelist() {
        let base = upstream(10);
        let proxy = proxy(
            &base,
            &[("/redirect", Some(10)), ("/file", None), ("/away", Some(10)), ("/loop", Some(10))],
        );
        assert_eq!(request(&proxy, &format!("{base}/redirect")).0, STATUS_OK);
        assert_eq!(request(&proxy, &format!("{base}/away")).0, STATUS_UPSTREAM_FAILED);
        assert_eq!(request(&proxy, &format!("{base}/loop")).0, STATUS_UPSTREAM_FAILED);
    }

    #[test]
    fn files_of_another_size_fail() {
        let base = upstream(10);
        let proxy = proxy(&base, &[("/file", Some(11))]);
        assert_eq!(request(&proxy, &format!("{base}/file")), (STATUS_UPSTREAM_FAILED, 0, vec![]));
    }

    struct Assets(&'static AssetProxy);

    impl webtransport::SessionHandler for Assets {
        fn session(&self, _id: u64, _session: webtransport::Session) {}
        fn datagram(&self, _id: u64, _data: Vec<u8>) {}
        fn serves_assets(&self) -> bool {
            true
        }
        fn asset_request(&self, remote: SocketAddr, request: String, response: AssetResponse) {
            self.0.handle(remote, request, response);
        }
    }

    #[test]
    fn web_transport_sessions_on_the_asset_path_download() {
        let base = upstream(300_000);
        let proxy: &'static AssetProxy = Box::leak(Box::new(proxy(&base, &[("/file", Some(300_000))])));
        let certificate = webtransport::Certificate::SelfSigned;
        let endpoint = webtransport::ServerEndpoint::start(0, certificate, Arc::new(Assets(proxy))).unwrap();
        let (port, hash) = (endpoint.local_port().unwrap(), endpoint.certificate_hash());
        let timeout = Duration::from_secs(10);
        let response = webtransport::request_asset("127.0.0.1", port, hash.as_deref(), &format!("{base}/file"), timeout);
        let response = response.unwrap();
        assert_eq!(response.len(), 9 + 300_000);
        assert_eq!(response[..9], [STATUS_OK, 0xe0, 0x93, 0x04, 0, 0, 0, 0, 0]);
        let denied = webtransport::request_asset("127.0.0.1", port, hash.as_deref(), "https://example.com/", timeout);
        assert_eq!(denied.unwrap(), [STATUS_DENIED, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// Downloads each file of the whitelist from its first mirror and the GitHub archive through its redirect.
    #[test]
    #[ignore = "downloads about 58 MB from the internet"]
    fn the_whitelist_downloads_from_the_internet() {
        let proxy = AssetProxy::shared();
        for url in [WHITELIST[0].0, WHITELIST[4].0, WHITELIST[9].0] {
            let (status, size, body) = request(proxy, url);
            assert_eq!((status, body.len() as u64), (STATUS_OK, size), "{url}");
        }
    }

    #[test]
    fn downloads_are_limited_per_ip_and_in_total() {
        let proxy = proxy("http://127.0.0.1:1", &[]);
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        let first = proxy.reserve(ip(1)).unwrap();
        assert!(proxy.reserve(ip(1)).is_none());
        let others: Vec<_> = (2..=MAX_DOWNLOADS as u8).map(|n| proxy.reserve(ip(n)).unwrap()).collect();
        assert!(proxy.reserve(ip(100)).is_none());
        drop(first);
        assert!(proxy.reserve(ip(1)).is_some());
        drop(others);
    }
}
