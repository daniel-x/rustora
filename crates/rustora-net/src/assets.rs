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
    /// Starts the download of a URL and calls back as it goes.
    pub type Fetcher = Rc<dyn Fn(String, Progress, Done)>;

    thread_local! {
        static FETCHER: RefCell<Option<Fetcher>> = const { RefCell::new(None) };
    }

    /// Sets how the page downloads the files of the whitelist.
    pub fn set_fetcher(fetcher: Fetcher) {
        FETCHER.with_borrow_mut(|f| *f = Some(fetcher));
    }

    /// Downloads the file at `url`.
    pub fn fetch(url: String, progress: Progress, done: Done) {
        match FETCHER.with_borrow(Clone::clone) {
            Some(fetcher) => fetcher(url, progress, done),
            None => done(Err("the page offers no asset downloads".to_string())),
        }
    }
}
