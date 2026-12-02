//! Process-owned preloaded files, copy-on-write overlays, handles, and directory searches.
mod calls;
mod journal;
mod legacy;
pub use journal::validate_save_journal;
#[cfg(test)]
#[path = "../../tests/unit/files/journal.rs"]
mod journal_tests;
mod paths;
mod profile;
mod search;
#[cfg(test)]
#[path = "../../tests/unit/files/mod.rs"]
mod tests;
mod transfer;
use crate::{Error, GuestMemory, Process, Result};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
};

struct Node {
    original: Arc<[u8]>,
    source: Option<Rc<FileSource>>,
    overlay: Option<Vec<u8>>,
}
pub(crate) type FileReader = dyn Fn(u64, usize) -> Result<Vec<u8>>;
pub(crate) type FileReaderInto = dyn Fn(u64, &mut [u8]) -> Result<()>;
struct FileSource {
    size: u64,
    read: Option<Rc<FileReader>>,
    read_into: Option<Rc<FileReaderInto>>,
}
impl Node {
    fn size(&self) -> u64 {
        self.overlay.as_ref().map_or_else(
            || {
                self.source
                    .as_ref()
                    .map_or(self.original.len() as u64, |s| s.size)
            },
            |bytes| bytes.len() as u64,
        )
    }
    fn read_into_slice(&self, offset: u64, dst: &mut [u8]) -> Result<usize> {
        let offset = offset.min(self.size());
        let length = dst.len().min((self.size() - offset) as usize);
        if length == 0 {
            return Ok(0);
        }
        if let Some(bytes) = &self.overlay {
            dst[..length].copy_from_slice(&bytes[offset as usize..offset as usize + length]);
            return Ok(length);
        }
        if let Some(source) = &self.source {
            if let Some(read_into) = &source.read_into {
                (read_into)(offset, &mut dst[..length])?;
                return Ok(length);
            }
            if let Some(read) = &source.read {
                let bytes = (read)(offset, length)?;
                if bytes.len() != length {
                    return Err(Error::Host("short read from selected game file".into()));
                }
                dst[..length].copy_from_slice(&bytes);
                return Ok(length);
            }
        }
        dst[..length].copy_from_slice(&self.original[offset as usize..offset as usize + length]);
        Ok(length)
    }
    fn read(&self, offset: u64, length: usize) -> Result<Cow<'_, [u8]>> {
        let offset = offset.min(self.size());
        let length = length.min((self.size() - offset) as usize);
        if length == 0 {
            return Ok(Cow::Borrowed(&[]));
        }
        if let Some(bytes) = &self.overlay {
            return Ok(Cow::Borrowed(
                &bytes[offset as usize..offset as usize + length],
            ));
        }
        if let Some(source) = &self.source {
            if let Some(read_into) = &source.read_into {
                let mut bytes = vec![0u8; length];
                (read_into)(offset, &mut bytes)?;
                return Ok(Cow::Owned(bytes));
            }
            if let Some(read) = &source.read {
                let bytes = (read)(offset, length)?;
                if bytes.len() != length {
                    return Err(Error::Host("short read from selected game file".into()));
                }
                return Ok(Cow::Owned(bytes));
            }
        }
        Ok(Cow::Borrowed(
            &self.original[offset as usize..offset as usize + length],
        ))
    }
    fn bytes(&self) -> Result<Cow<'_, [u8]>> {
        self.read(0, self.size() as usize)
    }
    fn writable(&mut self) -> Result<&mut Vec<u8>> {
        if self.overlay.is_none() {
            self.overlay = Some(self.bytes()?.into_owned());
        }
        Ok(self.overlay.as_mut().unwrap())
    }
}
struct Handle {
    path: String,
    node: Rc<RefCell<Node>>,
    position: u64,
    readable: bool,
    writable: bool,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Entry {
    name: String,
    size: u64,
    directory: bool,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Search {
    entries: Vec<Entry>,
    position: usize,
}
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct FilesSnapshot {
    cwd: String,
    next_handle: u32,
    searches: BTreeMap<u32, Search>,
    handles: Vec<(u32, String, u64, bool, bool)>,
    overlays: BTreeMap<String, Vec<u8>>,
    created_dirs: BTreeSet<String>,
    names: BTreeMap<String, String>,
    journal: Vec<u8>,
}

pub(crate) struct Files {
    entries: BTreeMap<String, Rc<RefCell<Node>>>,
    directories: BTreeSet<String>,
    // Lookup keys remain folded; enumeration returns the name supplied on creation.
    names: BTreeMap<String, String>,
    handles: BTreeMap<u32, Handle>,
    searches: BTreeMap<u32, Search>,
    next_handle: u32,
    cwd: String,
    journal: Vec<u8>,
}
impl Default for Files {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            directories: BTreeSet::from([String::new()]),
            names: BTreeMap::new(),
            handles: BTreeMap::new(),
            searches: BTreeMap::new(),
            next_handle: 0x40000000,
            cwd: String::new(),
            journal: Vec::new(),
        }
    }
}
impl Files {
    pub(crate) fn file_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.entries
            .get(&paths::normalize(&self.cwd, path))
            .map(|node| node.borrow().bytes().map(Cow::into_owned))
            .transpose()
    }

    pub(crate) fn add_file_source(
        &mut self,
        path: &str,
        size: u64,
        read: Rc<FileReader>,
    ) -> Result<()> {
        if size > u64::from(u32::MAX) {
            return Err(Error::InvalidRange);
        }
        self.add_file(path, &[])?;
        let path = paths::normalize("", path);
        self.entries[&path].borrow_mut().source = Some(Rc::new(FileSource {
            size,
            read: Some(read),
            read_into: None,
        }));
        Ok(())
    }

    pub(crate) fn add_file_source_into(
        &mut self,
        path: &str,
        size: u64,
        read_into: Rc<FileReaderInto>,
    ) -> Result<()> {
        if size > u64::from(u32::MAX) {
            return Err(Error::InvalidRange);
        }
        self.add_file(path, &[])?;
        let path = paths::normalize("", path);
        self.entries[&path].borrow_mut().source = Some(Rc::new(FileSource {
            size,
            read: None,
            read_into: Some(read_into),
        }));
        Ok(())
    }

    pub(crate) fn export_snapshot(&self) -> FilesSnapshot {
        let mut overlays = BTreeMap::new();
        for (path, node) in &self.entries {
            let n = node.borrow();
            if let Some(ov) = &n.overlay {
                overlays.insert(path.clone(), ov.clone());
            } else if n.source.is_none() && !n.original.is_empty() {
                // Keep small in-memory files (e.g. cropped splash) only if not already mounted.
            }
        }
        let handles = self
            .handles
            .iter()
            .map(|(&id, h)| (id, h.path.clone(), h.position, h.readable, h.writable))
            .collect();
        FilesSnapshot {
            cwd: self.cwd.clone(),
            next_handle: self.next_handle,
            searches: self.searches.clone(),
            handles,
            overlays,
            created_dirs: self.directories.clone(),
            names: self.names.clone(),
            journal: self.journal.clone(),
        }
    }

    /// Restore dynamic file state (`handles`, `overlays`, `cwd`, `searches`) onto an
    /// already-mounted read-only VFS (preserving all lazy `FileReaderInto` closures).
    pub(crate) fn restore_snapshot(&mut self, snap: FilesSnapshot) -> Result<()> {
        self.cwd = snap.cwd;
        self.next_handle = snap.next_handle;
        self.searches = snap.searches;
        self.journal = snap.journal;
        for dir in snap.created_dirs {
            self.directories.insert(dir);
        }
        for (k, v) in snap.names {
            self.names.entry(k).or_insert(v);
        }
        for (path, bytes) in snap.overlays {
            if let Some(node) = self.entries.get(&path) {
                node.borrow_mut().overlay = Some(bytes);
            } else {
                self.entries.insert(
                    path,
                    Rc::new(RefCell::new(Node {
                        original: Arc::from([]),
                        source: None,
                        overlay: Some(bytes),
                    })),
                );
            }
        }
        self.handles.clear();
        for (id, path, position, readable, writable) in snap.handles {
            if let Some(node) = self.entries.get(&path) {
                self.handles.insert(
                    id,
                    Handle {
                        path,
                        node: Rc::clone(node),
                        position,
                        readable,
                        writable,
                    },
                );
            }
        }
        Ok(())
    }

    /// The supplied bytes are copied once into immutable process-owned backing.
    pub fn add_file(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        let spelling = paths::preserve_case("", path);
        let path = spelling.to_lowercase();
        if path.is_empty() || path.contains(['*', '?']) {
            return Err(Error::Host("invalid preload path".into()));
        }
        if self.entries.contains_key(&path) {
            return Err(Error::Host(format!("duplicate preload path {path}")));
        }
        self.add_parents(&spelling);
        self.remember_name(&spelling);
        self.entries.insert(
            path,
            Rc::new(RefCell::new(Node {
                original: Arc::from(bytes),
                source: None,
                overlay: None,
            })),
        );
        Ok(())
    }
    fn add_parents(&mut self, path: &str) {
        let mut parent = path;
        while let Some((directory, _)) = parent.rsplit_once('/') {
            self.directories.insert(directory.to_lowercase());
            self.remember_name(directory);
            parent = directory;
        }
    }
    fn remember_name(&mut self, path: &str) {
        self.names
            .entry(path.to_lowercase())
            .or_insert_with(|| path.rsplit('/').next().unwrap_or("").to_owned());
    }
    pub fn owns_handle(&self, handle: u32) -> bool {
        self.handles.contains_key(&handle)
    }
    fn handle_id(&mut self) -> Result<u32> {
        let handle = self.next_handle;
        self.next_handle = self.next_handle.checked_add(1).ok_or(Error::OutOfMemory)?;
        if handle >= 0x80000000 {
            return Err(Error::OutOfMemory);
        }
        Ok(handle)
    }
    fn path<M: GuestMemory>(&self, process: &Process<M>, pointer: u32) -> Result<String> {
        Ok(paths::normalize(&self.cwd, &read_string(process, pointer)?))
    }
    fn cased_path<M: GuestMemory>(&self, process: &Process<M>, pointer: u32) -> Result<String> {
        Ok(paths::preserve_case(
            &self.cwd,
            &read_string(process, pointer)?,
        ))
    }
}

fn read_string<M: GuestMemory>(process: &Process<M>, address: u32) -> Result<String> {
    if address == 0 {
        return Ok(String::new());
    }
    Ok(process
        .read_c_string(address, 32768)?
        .into_iter()
        .map(char::from)
        .collect())
}
fn write_u32<M: GuestMemory>(process: &mut Process<M>, address: u32, value: u32) -> Result<()> {
    if address != 0 {
        process.write(address, &value.to_le_bytes())?;
    }
    Ok(())
}
fn read_u32<M: GuestMemory>(process: &Process<M>, address: u32) -> Result<u32> {
    let mut bytes = [0; 4];
    process.read(address, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}
fn output_string<M: GuestMemory>(
    process: &mut Process<M>,
    address: u32,
    capacity: u32,
    value: &str,
) -> Result<u32> {
    if capacity == 0 {
        return Ok(0);
    }
    let mut bytes: Vec<_> = value.bytes().take((capacity - 1) as usize).collect();
    let length = bytes.len() as u32;
    bytes.push(0);
    process.write(address, &bytes)?;
    Ok(length)
}
