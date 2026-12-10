// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! The files of the engine and support directories. Native builds use the file system of the system. The browser
//! build keeps the files in memory: the page fills them in before the start, from the data bundle and the browser
//! storage, and [`set_persist`] hands each change to the page, which writes it to the browser storage.

use std::io;
use std::path::{Path, PathBuf};

use web_time::SystemTime;

#[cfg(target_arch = "wasm32")]
pub use memory::*;
#[cfg(not(target_arch = "wasm32"))]
pub use native::*;

/// A change of a file, as [`set_persist`] reports it.
pub enum Change<'a> {
    Write(&'a [u8]),
    Remove,
}

/// The files of `dir` with their full paths, sorted by name.
pub fn read_dir_sorted(dir: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
    let dir = dir.as_ref();
    let mut paths = read_dir(dir)?;
    paths.sort();
    Ok(paths)
}

/// The text of the file at `path`.
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    let path = path.as_ref();
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;

    /// A file opened for reading.
    pub type ReadFile = std::fs::File;
    /// A file opened for writing.
    pub type WriteFile = std::fs::File;

    pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        let path = path.as_ref();
        std::fs::read(path)
    }

    pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
        let path = path.as_ref();
        let data = data.as_ref();
        std::fs::write(path, data)
    }

    pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        std::fs::create_dir_all(path)
    }

    pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        std::fs::remove_file(path)
    }

    pub fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        std::fs::remove_dir_all(path)
    }

    pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
        let from = from.as_ref();
        let to = to.as_ref();
        std::fs::rename(from, to)
    }

    /// The entries of `dir` with their full paths, in the order of the system.
    pub fn read_dir(dir: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
        let dir = dir.as_ref();
        Ok(std::fs::read_dir(dir)?.flatten().map(|e| e.path()).collect())
    }

    pub fn exists(path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        path.exists()
    }

    pub fn is_dir(path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        path.is_dir()
    }

    pub fn is_file(path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        path.is_file()
    }

    /// The length of the file at `path`.
    pub fn len(path: impl AsRef<Path>) -> io::Result<u64> {
        let path = path.as_ref();
        Ok(std::fs::metadata(path)?.len())
    }

    pub fn modified(path: impl AsRef<Path>) -> io::Result<SystemTime> {
        let path = path.as_ref();
        std::fs::metadata(path)?.modified()
    }

    pub fn open(path: impl AsRef<Path>) -> io::Result<ReadFile> {
        let path = path.as_ref();
        std::fs::File::open(path)
    }

    /// Creates or truncates the file at `path`.
    pub fn create(path: impl AsRef<Path>) -> io::Result<WriteFile> {
        let path = path.as_ref();
        std::fs::File::create(path)
    }

    /// Creates the file at `path`, or fails if it exists.
    pub fn create_new(path: impl AsRef<Path>) -> io::Result<WriteFile> {
        let path = path.as_ref();
        std::fs::OpenOptions::new().write(true).create_new(true).open(path)
    }

    /// Opens the file at `path` to write at its end, and creates it if needed.
    pub fn append(path: impl AsRef<Path>) -> io::Result<WriteFile> {
        let path = path.as_ref();
        std::fs::OpenOptions::new().append(true).create(true).open(path)
    }

    pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    /// Native builds write to the file system directly.
    pub fn set_persist(_persist: Box<dyn Fn(&Path, Change)>) {}
}

#[cfg(target_arch = "wasm32")]
mod memory {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    enum Node {
        Dir,
        File { data: Rc<Vec<u8>>, modified: SystemTime },
    }

    #[derive(Default)]
    struct Disk {
        nodes: BTreeMap<PathBuf, Node>,
        persist: Option<Box<dyn Fn(&Path, Change)>>,
    }

    thread_local! {
        static DISK: RefCell<Disk> = RefCell::new(Disk::default());
    }

    fn not_found(path: &Path) -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, path.display().to_string())
    }

    fn with<T>(f: impl FnOnce(&mut Disk) -> T) -> T {
        DISK.with_borrow_mut(f)
    }

    impl Disk {
        fn add_dirs(&mut self, path: &Path) {
            for dir in path.ancestors().skip(1) {
                if dir.as_os_str().is_empty() || self.nodes.contains_key(dir) {
                    break;
                }
                self.nodes.insert(dir.to_path_buf(), Node::Dir);
            }
        }

        fn store(&mut self, path: &Path, data: Vec<u8>, persist: bool) {
            self.add_dirs(path);
            if persist && let Some(p) = &self.persist {
                p(path, Change::Write(&data));
            }
            let node = Node::File {
                data: Rc::new(data),
                modified: SystemTime::now(),
            };
            self.nodes.insert(path.to_path_buf(), node);
        }

        fn remove(&mut self, path: &Path) -> bool {
            let file = matches!(self.nodes.remove(path), Some(Node::File { .. }));
            if file && let Some(p) = &self.persist {
                p(path, Change::Remove);
            }
            file
        }

        fn below(&self, dir: &Path) -> Vec<PathBuf> {
            self.nodes.keys().filter(|p| p.starts_with(dir) && *p != dir).cloned().collect()
        }
    }

    /// Adds a file that the page loaded, without a report to the persistence hook.
    pub fn insert(path: impl AsRef<Path>, data: Vec<u8>) {
        let path = path.as_ref();
        with(|d| d.store(path, data, false));
    }

    /// Sets the hook that writes each change to the browser storage.
    pub fn set_persist(persist: Box<dyn Fn(&Path, Change)>) {
        with(|d| d.persist = Some(persist));
    }

    pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        let path = path.as_ref();
        with(|d| match d.nodes.get(path) {
            Some(Node::File { data, .. }) => Ok(data.as_ref().clone()),
            _ => Err(not_found(path)),
        })
    }

    pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
        let path = path.as_ref();
        let data = data.as_ref();
        with(|d| d.store(path, data.to_vec(), true));
        Ok(())
    }

    pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        with(|d| {
            d.add_dirs(path);
            d.nodes.entry(path.to_path_buf()).or_insert(Node::Dir);
        });
        Ok(())
    }

    pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        with(|d| d.remove(path)).then_some(()).ok_or_else(|| not_found(path))
    }

    pub fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        with(|d| {
            for p in d.below(path) {
                d.remove(&p);
            }
            d.nodes.remove(path).map(|_| ()).ok_or_else(|| not_found(path))
        })
    }

    pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
        let from = from.as_ref();
        let to = to.as_ref();
        let data = read(from)?;
        write(to, &data)?;
        remove_file(from)
    }

    /// The entries of `dir` with their full paths, sorted by name.
    pub fn read_dir(dir: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
        let dir = dir.as_ref();
        with(|d| match d.nodes.get(dir) {
            Some(Node::Dir) => Ok(d.below(dir).into_iter().filter(|p| p.parent() == Some(dir)).collect()),
            _ => Err(not_found(dir)),
        })
    }

    pub fn exists(path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        with(|d| d.nodes.contains_key(path))
    }

    pub fn is_dir(path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        with(|d| matches!(d.nodes.get(path), Some(Node::Dir)))
    }

    pub fn is_file(path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        with(|d| matches!(d.nodes.get(path), Some(Node::File { .. })))
    }

    /// The length of the file at `path`.
    pub fn len(path: impl AsRef<Path>) -> io::Result<u64> {
        let path = path.as_ref();
        with(|d| match d.nodes.get(path) {
            Some(Node::File { data, .. }) => Ok(data.len() as u64),
            _ => Err(not_found(path)),
        })
    }

    pub fn modified(path: impl AsRef<Path>) -> io::Result<SystemTime> {
        let path = path.as_ref();
        with(|d| match d.nodes.get(path) {
            Some(Node::File { modified, .. }) => Ok(*modified),
            _ => Err(not_found(path)),
        })
    }

    /// The absolute path of `path` without `.` and `..` parts. The memory has no links.
    pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
        let path = path.as_ref();
        let mut out = PathBuf::from("/");
        for part in path.components() {
            match part {
                std::path::Component::ParentDir => {
                    out.pop();
                }
                std::path::Component::Normal(name) => out.push(name),
                _ => {}
            }
        }
        if exists(&out) { Ok(out) } else { Err(not_found(path)) }
    }

    /// A file opened for reading: a copy of its data at the time it was opened.
    pub type ReadFile = io::Cursor<Vec<u8>>;

    pub fn open(path: impl AsRef<Path>) -> io::Result<ReadFile> {
        let path = path.as_ref();
        read(path).map(io::Cursor::new)
    }

    /// A file opened for writing. The written data goes to the file at each flush and when the file is dropped.
    pub struct WriteFile {
        path: PathBuf,
        data: Vec<u8>,
        stored: usize,
    }

    impl io::Write for WriteFile {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.data.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.stored != self.data.len() {
                self.stored = self.data.len();
                write(&self.path, &self.data)?;
            }
            Ok(())
        }
    }

    impl Drop for WriteFile {
        fn drop(&mut self) {
            let _ = io::Write::flush(self);
        }
    }

    fn writer(path: &Path, data: Vec<u8>) -> io::Result<WriteFile> {
        write(path, &data)?;
        Ok(WriteFile {
            path: path.to_path_buf(),
            stored: data.len(),
            data,
        })
    }

    /// Creates or truncates the file at `path`.
    pub fn create(path: impl AsRef<Path>) -> io::Result<WriteFile> {
        let path = path.as_ref();
        writer(path, Vec::new())
    }

    /// Creates the file at `path`, or fails if it exists.
    pub fn create_new(path: impl AsRef<Path>) -> io::Result<WriteFile> {
        let path = path.as_ref();
        if exists(path) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, path.display().to_string()));
        }
        create(path)
    }

    /// Opens the file at `path` to write at its end, and creates it if needed.
    pub fn append(path: impl AsRef<Path>) -> io::Result<WriteFile> {
        let path = path.as_ref();
        writer(path, read(path).unwrap_or_default())
    }
}
