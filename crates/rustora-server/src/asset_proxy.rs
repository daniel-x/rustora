// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! rustora: the asset proxy of a server, which OpenRA does not have (`docs/webtransport-protocol.md`). Web clients
//! cannot download the game content from its mirrors, because the mirrors do not allow other sites. A server with
//! `--asset-proxy` downloads the files of a fixed whitelist for them and passes the bytes on. Each file stays in memory
//! from its first download on, never on disk; clients that ask during that download follow it.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use rustora_net::assets;
use rustora_net::webtransport::AssetResponse;

/// The response starts with a status byte and the content length (u64, little endian); only [`STATUS_OK`] has content.
pub const STATUS_OK: u8 = 0;
/// The request is not a URL of the whitelist.
pub const STATUS_DENIED: u8 = 1;
/// The client or the server already runs as many downloads as allowed.
pub const STATUS_BUSY: u8 = 2;
/// The upstream server failed, redirected to a URL off the whitelist or sent a file of another size.
pub const STATUS_UPSTREAM_FAILED: u8 = 3;
/// The server has no map with the requested uid and passes no map downloads on.
pub const STATUS_NOT_FOUND: u8 = 4;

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
    /// The file that the URL serves; the mirrors of a file share its copy in memory.
    pub file: usize,
}

/// The proxy with its whitelist and the downloads that run.
pub struct AssetProxy {
    sources: Vec<Source>,
    agent: ureq::Agent,
    running: Mutex<HashSet<IpAddr>>,
    /// The files downloaded or being downloaded, by [`Source::file`]. They stay in memory for the life of the process
    /// and never go to disk.
    cache: Mutex<HashMap<usize, Arc<Entry>>>,
    /// The map repository whose queries and map downloads pass, [`assets::MAP_REPOSITORY`] but in tests.
    map_repository: String,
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
            cache: Mutex::new(HashMap::new()),
            map_repository: assets::MAP_REPOSITORY.to_string(),
        }
    }

    /// The proxy of the process for the whitelist, so its limits hold for all server instances.
    pub fn shared() -> &'static AssetProxy {
        static PROXY: OnceLock<AssetProxy> = OnceLock::new();
        PROXY.get_or_init(|| {
            let files = assets::FILES.iter().enumerate();
            let files = files.flat_map(|(i, f)| f.urls.iter().map(move |url| (*url, Some(f.size), i)));
            let redirects = assets::REDIRECT_TARGETS.iter().map(|url| (*url, None, usize::MAX));
            let sources = files.chain(redirects);
            let sources = sources
                .map(|(url, size, file)| Source {
                    url: url.into(),
                    size,
                    file,
                })
                .collect();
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
        if assets::is_map_url_of(&self.map_repository, url) {
            return self.transfer_map(ip, url, response);
        }
        let Some(source) = self.source(url).filter(|s| s.size.is_some_and(|size| size <= MAX_SIZE)) else {
            let _ = write_status(response, STATUS_DENIED, 0);
            return ("denied".into(), 0);
        };
        let (size, file) = (source.size.unwrap_or_default(), source.file);
        let Some(_slot) = self.reserve(ip) else {
            let _ = write_status(response, STATUS_BUSY, 0);
            return ("busy".into(), 0);
        };
        let (entry, fresh) = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            match cache.get(&file) {
                Some(entry) => (entry.clone(), false),
                None => {
                    let entry = Arc::new(Entry::new(size));
                    cache.insert(file, entry.clone());
                    (entry, true)
                }
            }
        };
        if fresh {
            self.download(url, size, file, &entry, response)
        } else {
            entry.follow(size, response)
        }
    }

    /// Passes on a query or a map download of the map repository. The answer goes to memory first, up to
    /// [`assets::MAX_MAP_SIZE`], since it may come without a length; it does not stay there.
    fn transfer_map(&self, ip: IpAddr, url: &str, response: &mut impl Write) -> (String, u64) {
        let Some(_slot) = self.reserve(ip) else {
            let _ = write_status(response, STATUS_BUSY, 0);
            return ("busy".into(), 0);
        };
        let mut data = Vec::new();
        let read = self.open(url, None).and_then(|body| {
            body.take(assets::MAX_MAP_SIZE + 1)
                .read_to_end(&mut data)
                .map_err(|e| e.to_string())
        });
        if let Err(e) = read {
            let _ = write_status(response, STATUS_UPSTREAM_FAILED, 0);
            return (format!("upstream failed: {e}"), 0);
        }
        if data.len() as u64 > assets::MAX_MAP_SIZE {
            let _ = write_status(response, STATUS_UPSTREAM_FAILED, 0);
            return ("upstream failed: larger than the map limit".into(), 0);
        }
        if let Err(e) = write_status(response, STATUS_OK, data.len() as u64).and_then(|()| response.write_all(&data)) {
            return (format!("client gone: {e}"), 0);
        }
        ("ok".into(), data.len() as u64)
    }

    /// Downloads `url` into `entry`, which other clients follow, and sends it to `response` on the way. The download
    /// goes on when this client leaves, for the others and the later ones. A failed download leaves the memory.
    fn download(&self, url: &str, size: u64, file: usize, entry: &Entry, response: &mut impl Write) -> (String, u64) {
        let fail = |reason: String, sent: u64| {
            entry.finish(Phase::Failed);
            self.cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&file);
            (reason, sent)
        };
        let mut body = match self.open(url, Some(size)) {
            Ok(body) => body,
            Err(e) => {
                let _ = write_status(response, STATUS_UPSTREAM_FAILED, 0);
                return fail(format!("upstream failed: {e}"), 0);
            }
        };
        entry.finish(Phase::Running);
        let mut client = write_status(response, STATUS_OK, size).err();
        let mut buffer = vec![0u8; BUFFER];
        let mut sent = 0u64;
        let mut read_total = 0u64;
        while read_total < size {
            let wanted = buffer.len().min((size - read_total) as usize);
            let read = match body.read(&mut buffer[..wanted]) {
                Ok(0) => return fail(format!("upstream ended early at {read_total} of {size}"), sent),
                Ok(n) => n,
                Err(e) => return fail(format!("upstream failed: {e}"), sent),
            };
            entry.append(&buffer[..read]);
            read_total += read as u64;
            if client.is_none() {
                match response.write_all(&buffer[..read]) {
                    Ok(()) => sent += read as u64,
                    Err(e) => client = Some(e),
                }
            }
        }
        entry.finish(Phase::Done);
        match client {
            None => ("ok".into(), sent),
            Some(e) => (format!("client gone: {e}; the download went on into memory"), sent),
        }
    }

    /// The body of `url` with status 200, after at most [`MAX_REDIRECTS`] redirects to URLs of the whitelist. A file
    /// of the whitelist has the `size` it announces; without a `size`, `url` is one of the map repository, and so are
    /// its redirects.
    fn open(&self, url: &str, size: Option<u64>) -> Result<impl Read + use<>, String> {
        let limit = size.unwrap_or(assets::MAX_MAP_SIZE + 1);
        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let mut upstream = self.agent.get(&current).call().map_err(|e| e.to_string())?;
            let status = upstream.status().as_u16();
            if status == 200 {
                let length = upstream.body().content_length();
                if let (Some(length), Some(size)) = (length, size)
                    && length != size
                {
                    return Err(format!("size {length} instead of {size}"));
                }
                return Ok(upstream.into_body().into_with_config().limit(limit).reader());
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
            let allowed = match size {
                Some(_) => self.source(&location).is_some(),
                None => assets::is_map_url_of(&self.map_repository, &location),
            };
            if !allowed {
                return Err("redirect off the whitelist".into());
            }
            current = location;
        }
        Err("too many redirects".into())
    }
}

/// How far the download of a file in memory is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The upstream server has not answered yet.
    Opening,
    Running,
    Done,
    Failed,
}

/// A file in memory, which its first download fills while other clients follow it.
struct Entry {
    state: Mutex<(Phase, Vec<u8>)>,
    changed: Condvar,
}

impl Entry {
    fn new(size: u64) -> Entry {
        Entry {
            state: Mutex::new((Phase::Opening, Vec::with_capacity(size as usize))),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Phase, Vec<u8>)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn append(&self, data: &[u8]) {
        self.lock().1.extend_from_slice(data);
        self.changed.notify_all();
    }

    fn finish(&self, phase: Phase) {
        self.lock().0 = phase;
        self.changed.notify_all();
    }

    /// Waits up to [`RESPONSE_TIMEOUT`] until the phase is past `Opening` and the data is longer than `have`; returns
    /// the phase and the new data.
    fn next(&self, have: usize) -> (Phase, Vec<u8>) {
        let state = self.lock();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, RESPONSE_TIMEOUT, |(phase, data)| {
                *phase == Phase::Opening || (*phase == Phase::Running && data.len() <= have)
            })
            .unwrap_or_else(|e| e.into_inner());
        let end = state.1.len().min(have + BUFFER);
        (state.0, state.1[have.min(end)..end].to_vec())
    }

    /// Sends the file to `response` as the download that fills it goes on, or at once if it is complete.
    fn follow(&self, size: u64, response: &mut impl Write) -> (String, u64) {
        let mut sent = 0u64;
        let mut started = false;
        loop {
            let (phase, data) = self.next(sent as usize);
            if phase == Phase::Opening || phase == Phase::Failed || (data.is_empty() && phase != Phase::Done) {
                if !started {
                    let _ = write_status(response, STATUS_UPSTREAM_FAILED, 0);
                }
                return (format!("the download this client followed failed at {sent} of {size}"), sent);
            }
            if !started {
                if let Err(e) = write_status(response, STATUS_OK, size) {
                    return (format!("client gone: {e}"), 0);
                }
                started = true;
            }
            if data.is_empty() {
                return ("ok from memory".into(), sent);
            }
            if let Err(e) = response.write_all(&data) {
                return (format!("client gone: {e}"), sent);
            }
            sent += data.len() as u64;
        }
    }
}

pub(crate) fn write_status(response: &mut impl Write, status: u8, size: u64) -> std::io::Result<()> {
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The path of a map download, which the local HTTP server answers like `/file`.
    const MAP_PATH: &str = "/30f788ead6d07f79b91b9d562e5d0ed5ddd09175";

    /// A local HTTP server that answers each request by its path: `/file` and [`MAP_PATH`] with `size` bytes of 7, `/redirect` and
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
                    "/file" | MAP_PATH => format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n"),
                    "/redirect" => format!("HTTP/1.1 302 Found\r\nLocation: {host}/file\r\nContent-Length: 0\r\n"),
                    "/loop" => format!("HTTP/1.1 302 Found\r\nLocation: {host}/loop\r\nContent-Length: 0\r\n"),
                    "/away" => "HTTP/1.1 302 Found\r\nLocation: http://example.com/\r\nContent-Length: 0\r\n".into(),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n".into(),
                };
                let _ = stream.write_all(format!("{head}Connection: close\r\n\r\n").as_bytes());
                if path == "/file" || path == MAP_PATH {
                    let _ = stream.write_all(&vec![7u8; size]);
                }
            }
        });
        base
    }

    fn proxy(base: &str, entries: &[(&str, Option<u64>)]) -> AssetProxy {
        let sources = entries
            .iter()
            .enumerate()
            .map(|(file, &(path, size))| Source {
                url: format!("{base}{path}"),
                size,
                file,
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
    fn a_complete_download_is_answered_from_memory_afterwards() {
        let base = upstream(100_000);
        let mut proxy = proxy(&base, &[("/file", Some(100_000))]);
        let first = request(&proxy, &format!("{base}/file"));
        proxy.sources[0].url = format!("{base}/gone");
        let second = request(&proxy, &format!("{base}/gone"));
        assert_eq!(first, second);
        assert_eq!((second.0, second.2.len()), (STATUS_OK, 100_000));
    }

    /// A local HTTP server that sends `size` bytes of 9 slowly, in 10 parts, and counts its requests.
    fn slow_upstream(size: usize, requests: Arc<AtomicUsize>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                requests.fetch_add(1, Ordering::Relaxed);
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                while reader.read_line(&mut String::new()).unwrap() > 2 {}
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(head.as_bytes());
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = stream.write_all(&vec![9u8; size / 10]);
                }
            }
        });
        base
    }

    #[test]
    fn a_client_follows_a_running_download_of_another() {
        let requests = Arc::new(AtomicUsize::new(0));
        let base = slow_upstream(100_000, requests.clone());
        let proxy: &'static AssetProxy = Box::leak(Box::new(proxy(&base, &[("/slow", Some(100_000))])));
        let url = format!("{base}/slow");
        let first = {
            let url = url.clone();
            std::thread::spawn(move || {
                let mut response = Vec::new();
                proxy.serve(IpAddr::from([10, 0, 0, 1]), &url, &mut response);
                response
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        let mut second = Vec::new();
        proxy.serve(IpAddr::from([10, 0, 0, 2]), &url, &mut second);
        let first = first.join().unwrap();
        assert_eq!(first, second);
        assert_eq!((second[0], second.len()), (STATUS_OK, 9 + 100_000));
        assert!(second[9..].iter().all(|&b| b == 9));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn map_repository_urls_pass_through() {
        let base = upstream(1000);
        let mut proxy = proxy(&base, &[]);
        proxy.map_repository = format!("{base}/");
        let (status, size, body) = request(&proxy, &format!("{base}{MAP_PATH}"));
        assert_eq!((status, size, body.len()), (STATUS_OK, 1000, 1000));
        let missing = request(&proxy, &format!("{base}/{}", "0".repeat(40)));
        assert_eq!(missing.0, STATUS_UPSTREAM_FAILED);
        assert_eq!(request(&proxy, &format!("{base}/file")).0, STATUS_DENIED);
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
        for url in assets::FILES.iter().map(|f| f.urls[0]) {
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
