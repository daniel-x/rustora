// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The whitelist of the asset proxy (`docs/webtransport-protocol.md`): the content files that servers with
//! `--asset-proxy` download for web clients, and where the browser build fetches them through a server.

/// A file of the whitelist.
pub struct AssetFile {
    /// The `MirrorList` of `downloads.yaml` whose mirrors serve the file, or `None` for a file with a plain `URL`.
    pub mirror_list: Option<&'static str>,
    /// The URLs that serve the file.
    pub urls: &'static [&'static str],
    pub size: u64,
}

/// The RA quick install and the C&C base files of `downloads.yaml`, and the OpenRA release archive of `ASSETS.md`.
pub const FILES: &[AssetFile] = &[
    AssetFile {
        mirror_list: Some("https://www.openra.net/packages/ra-quickinstall-mirrors.txt"),
        urls: &[
            "https://openra.baxxster.no/openra/ra-quickinstall.zip",
            "https://openra.ppmsite.com/ra-quickinstall.zip",
            "https://republic.community/hosted/files/command-and-conquer/openra/ra-quickinstall.zip",
            "https://openra.0x47.net/ra-quickinstall.zip",
        ],
        size: 13_502_031,
    },
    AssetFile {
        mirror_list: Some("https://www.openra.net/packages/cnc-mirrors.txt"),
        urls: &[
            "https://openra.ppmsite.com/cnc-packages.zip",
            "https://srvdonate.ut.mephi.ru/openra/cnc-packages.zip",
            "https://openra.baxxster.no/openra/cnc-packages.zip",
            "https://openra.0x47.net/cnc-packages.zip",
            "https://republic.community/hosted/files/command-and-conquer/openra/cnc-packages.zip",
        ],
        size: 7_911_636,
    },
    AssetFile {
        mirror_list: None,
        urls: &["https://github.com/OpenRA/OpenRA/archive/refs/tags/release-20250330.zip"],
        size: 36_266_878,
    },
];

/// The URLs that the proxy follows only as redirect targets of the [`FILES`].
pub const REDIRECT_TARGETS: &[&str] = &["https://codeload.github.com/OpenRA/OpenRA/zip/refs/tags/release-20250330"];

/// The map repository (`WebServices.MapRepository`). The proxy passes on its map queries and map downloads by map hash.
pub const MAP_REPOSITORY: &str = "https://resource.openra.net/map/";
/// The most maps of one query, `QUERY_BATCH_SIZE` of the client.
pub const MAX_MAPS_PER_QUERY: usize = 50;
/// The largest answer of the map repository that the proxy passes on.
pub const MAX_MAP_SIZE: u64 = 16 << 20;

/// The asset session of a game server (`docs/webtransport-protocol.md`), which answers map queries and map
/// downloads from the server's own maps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetEndpoint {
    pub host: String,
    pub port: u16,
    /// The hex SHA-256 hash of a self-signed certificate, `None` for a certificate that the system trusts.
    pub certificate_hash: Option<String>,
}

impl AssetEndpoint {
    /// `host:port`, with brackets around an IPv6 host.
    pub fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// The content of an asset response (`status:u8, length:u64` and the content), or why there is none.
pub fn parse_response(response: &[u8]) -> Result<Vec<u8>, String> {
    let (head, body) = response.split_at_checked(9).ok_or("the response broke off")?;
    let length = u64::from_le_bytes(head[1..].try_into().unwrap_or_default());
    match head[0] {
        0 if body.len() as u64 == length => Ok(body.to_vec()),
        0 => Err("the response broke off".to_string()),
        1 => Err("denied".to_string()),
        2 => Err("busy".to_string()),
        3 => Err("the upstream server failed".to_string()),
        4 => Err("not found".to_string()),
        status => Err(format!("status {status}")),
    }
}

/// A query of map details (`hash/<uid>,<uid>/yaml`) or a map download (`<uid>`) of the map repository; a map uid is a
/// SHA1 in lower case hex.
pub fn is_map_url(url: &str) -> bool {
    is_map_url_of(MAP_REPOSITORY, url)
}

/// [`is_map_url`] for the map repository at `repository`.
pub fn is_map_url_of(repository: &str, url: &str) -> bool {
    let Some(rest) = url.strip_prefix(repository) else {
        return false;
    };
    match rest.strip_prefix("hash/").and_then(|r| r.strip_suffix("/yaml")) {
        Some(list) => list.split(',').count() <= MAX_MAPS_PER_QUERY && list.split(',').all(is_map_uid),
        None => is_map_uid(rest),
    }
}

/// The uid of a map download URL of the map repository, which a game server answers from its own maps.
pub fn map_download_uid(url: &str) -> Option<&str> {
    url.strip_prefix(MAP_REPOSITORY).filter(|uid| is_map_uid(uid))
}

/// The uids of a map details query URL of the map repository, which a game server answers from its own maps.
pub fn map_query_uids(url: &str) -> Option<Vec<&str>> {
    url.strip_prefix(MAP_REPOSITORY)
        .filter(|_| is_map_url(url))
        .and_then(|rest| rest.strip_prefix("hash/")?.strip_suffix("/yaml"))
        .map(|list| list.split(',').collect())
}

/// Whether `s` has the form of a map uid, 40 lowercase hex digits.
pub fn is_map_uid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The whitelisted URLs of a download of `downloads.yaml` with the mirror list `mirror_list` or the URL `url`.
pub fn urls_of(mirror_list: Option<&str>, url: Option<&str>) -> Vec<&'static str> {
    match (mirror_list, url) {
        (Some(list), _) => FILES
            .iter()
            .filter(|f| f.mirror_list == Some(list))
            .flat_map(|f| f.urls)
            .copied()
            .collect(),
        (None, Some(url)) => FILES.iter().flat_map(|f| f.urls).copied().filter(|u| *u == url).collect(),
        (None, None) => Vec::new(),
    }
}

#[cfg(target_arch = "wasm32")]
pub use fetch::*;

/// The downloads of a browser build, which the page carries out through a server with an asset proxy.
#[cfg(target_arch = "wasm32")]
mod fetch {
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Reports the bytes read so far and the size of the file, if known.
    pub type Progress = Box<dyn Fn(u64, Option<u64>)>;
    /// Takes the file or the reason of the failure.
    pub type Done = Box<dyn FnOnce(Result<Vec<u8>, String>)>;
    /// Starts the download of a URL from the given server, or else from the asset servers of the page, and calls
    /// back as it goes.
    pub type Fetcher = Rc<dyn Fn(Option<String>, String, Progress, Done)>;

    thread_local! {
        static FETCHER: RefCell<Option<Fetcher>> = const { RefCell::new(None) };
    }

    /// Sets how the page downloads the files of the whitelist.
    pub fn set_fetcher(fetcher: Fetcher) {
        FETCHER.with_borrow_mut(|f| *f = Some(fetcher));
    }

    /// Downloads the file at `url` through the asset servers of the page.
    pub fn fetch(url: String, progress: Progress, done: Done) {
        fetch_through(None, url, progress, done);
    }

    /// Downloads the file at `url` through the server at `server` (`host:port`) only.
    pub fn fetch_from(server: String, url: String, progress: Progress, done: Done) {
        fetch_through(Some(server), url, progress, done);
    }

    fn fetch_through(server: Option<String>, url: String, progress: Progress, done: Done) {
        match FETCHER.with_borrow(Clone::clone) {
            Some(fetcher) => fetcher(server, url, progress, done),
            None => done(Err("the page offers no asset downloads".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_urls_are_queries_and_downloads_by_map_hash() {
        let uid = "30f788ead6d07f79b91b9d562e5d0ed5ddd09175";
        assert!(is_map_url(&format!("{MAP_REPOSITORY}{uid}")));
        assert!(is_map_url(&format!("{MAP_REPOSITORY}hash/{uid},{uid}/yaml")));
        assert!(!is_map_url(&format!("{MAP_REPOSITORY}{}", uid.to_uppercase())));
        assert!(!is_map_url(&format!("{MAP_REPOSITORY}{uid}/../x")));
        assert!(!is_map_url(&format!("{MAP_REPOSITORY}hash//yaml")));
        assert!(!is_map_url(&format!("{MAP_REPOSITORY}hash/{}/yaml", vec![uid; 51].join(","))));
        assert!(!is_map_url(&format!("https://example.com/map/{uid}")));
        assert_eq!(map_download_uid(&format!("{MAP_REPOSITORY}{uid}")), Some(uid));
        assert_eq!(map_download_uid(&format!("{MAP_REPOSITORY}hash/{uid}/yaml")), None);
        assert_eq!(
            map_query_uids(&format!("{MAP_REPOSITORY}hash/{uid},{uid}/yaml")),
            Some(vec![uid, uid])
        );
        assert_eq!(map_query_uids(&format!("{MAP_REPOSITORY}{uid}")), None);
    }

    #[test]
    fn responses_carry_status_and_length() {
        assert_eq!(parse_response(&[0, 2, 0, 0, 0, 0, 0, 0, 0, 7, 8]), Ok(vec![7, 8]));
        assert!(parse_response(&[0, 3, 0, 0, 0, 0, 0, 0, 0, 7, 8]).is_err());
        assert_eq!(parse_response(&[4, 0, 0, 0, 0, 0, 0, 0, 0]), Err("not found".to_string()));
    }
}
