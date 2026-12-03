//! `localStorage` persisted to one JSON file per game. A writer thread owns the stored map, takes each change the
//! page makes, and rewrites the file at most every 100 ms, so a change costs the game thread one channel send.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::{
    cell::RefCell,
    fs::{self, OpenOptions, TryLockError},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::worker::{SHUTDOWN_TIMEOUT, join_until};

const WRITE_INTERVAL: Duration = Duration::from_millis(100);
const LOCK_SUFFIX: &str = ".lock";

pub enum Change {
    Set(String, String),
    Remove(String),
    Clear,
}

/// The stored entries in the order their keys were first set, which is the order Edge returns them in, across a
/// restart too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entries(Vec<(String, String)>);

impl Entries {
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.iter().map(|(key, _)| key)
    }
    pub fn get(&self, key: &str) -> Option<&String> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    fn set(&mut self, key: String, value: String) {
        match self.0.iter_mut().find(|(name, _)| *name == key) {
            Some((_, current)) => *current = value,
            None => self.0.push((key, value)),
        }
    }
    fn remove(&mut self, key: &str) {
        self.0.retain(|(name, _)| name != key);
    }
    fn clear(&mut self) {
        self.0.clear();
    }
}

impl IntoIterator for Entries {
    type Item = (String, String);
    type IntoIter = std::vec::IntoIter<(String, String)>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

pub struct Store {
    changes: RefCell<Option<Sender<Change>>>,
    writer: RefCell<Option<JoinHandle<()>>>,
}

/// The default `localStorage` file for the game whose entry module is `entry`:
/// `<local app data>/threejsc/<folder>-<hash>/localStorage.json`, where `<folder>` is the name of the entry's
/// folder and `<hash>` is 16 hex digits of FNV-1a over its absolute path, lowercased with forward slashes. Two games
/// built to folders of the same name get different files, and a rebuild in place keeps its file.
pub fn default_path(entry: &Path, local_app_data: &Path) -> PathBuf {
    let absolute = std::path::absolute(entry).unwrap_or_else(|_| entry.to_owned());
    let key = absolute.to_string_lossy().replace('\\', "/").to_lowercase();
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let folder: String = absolute
        .parent()
        .and_then(Path::file_name)
        .map_or_else(|| "game".into(), |name| name.to_string_lossy().into_owned())
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    local_app_data
        .join("threejsc")
        .join(format!("{folder}-{hash:016x}"))
        .join("localStorage.json")
}

pub fn cookies_path(storage_path: &Path) -> Result<PathBuf> {
    const COOKIES_FILE: &str = "cookies.json";
    if storage_name_matches(storage_path, |name| name == COOKIES_FILE) {
        anyhow::bail!(
            "localStorage path is reserved for cookies: {}",
            storage_path.display()
        );
    }
    Ok(storage_path.with_file_name(COOKIES_FILE))
}

fn storage_name_matches(path: &Path, matches: impl Fn(&str) -> bool) -> bool {
    let matches_path = |path: &Path| {
        path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            #[cfg(windows)]
            let name = name
                .split(':')
                .next()
                .unwrap_or_default()
                .trim_end_matches([' ', '.'])
                .to_ascii_lowercase();
            matches(&name)
        })
    };
    matches_path(path)
        || (cfg!(windows) && fs::canonicalize(path).is_ok_and(|resolved| matches_path(&resolved)))
}

/// One store file. The current form is an array of `[key, value]` pairs in insertion order; an older file is one
/// JSON object, whose entries are taken in its order.
#[derive(Deserialize)]
#[serde(untagged)]
enum File {
    Pairs(Vec<(String, String)>),
    Object(std::collections::BTreeMap<String, String>),
}

/// Reads a store file, which holds an array of key and value pairs or an older JSON object of string values.
pub fn read(path: &Path) -> Result<Entries> {
    match fs::read(path) {
        Ok(bytes) => {
            let file: File = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()))?;
            Ok(match file {
                File::Pairs(pairs) => Entries(pairs),
                File::Object(object) => Entries(object.into_iter().collect()),
            })
        }
        Err(error)
            if error.kind() == ErrorKind::NotFound
                && matches!(fs::symlink_metadata(path), Err(error) if error.kind() == ErrorKind::NotFound) =>
        {
            Ok(Entries::default())
        }
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

// Leave the sidecar in place so all processes always lock the same file, even after replacing the save.
fn lock(path: &Path) -> Result<fs::File> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(LOCK_SUFFIX);
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open storage lock for {}", path.display()))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => {
            anyhow::bail!("storage already in use: {}", path.display())
        }
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock storage for {}", path.display()))
        }
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Replaces the file in one rename, so a crash leaves the old contents or the new ones.
fn write(path: &Path, entries: &Entries) -> Result<()> {
    let parent = parent(path);
    let mut partial = tempfile::NamedTempFile::new_in(parent)?;
    partial.write_all(&serde_json::to_vec(&entries.0)?)?;
    partial.as_file().sync_all()?;
    partial.persist(path)?;
    #[cfg(unix)]
    fs::File::open(parent)?
        .sync_all()
        .context("sync storage directory after replacement")?;
    Ok(())
}

fn apply(entries: &mut Entries, change: Change) {
    match change {
        Change::Set(key, value) => entries.set(key, value),
        Change::Remove(key) => entries.remove(&key),
        Change::Clear => entries.clear(),
    }
}

fn run(path: &Path, mut entries: Entries, changes: &Receiver<Change>, log: &dyn Fn(String)) {
    let mut last_write = Instant::now() - WRITE_INTERVAL;
    loop {
        let Ok(change) = changes.recv() else { return };
        apply(&mut entries, change);
        // Gathers the changes that arrive before the next write is due, and the rest of a closed channel's.
        let mut open = true;
        loop {
            let wait = (last_write + WRITE_INTERVAL).saturating_duration_since(Instant::now());
            match changes.recv_timeout(wait) {
                Ok(change) => apply(&mut entries, change),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    open = false;
                    break;
                }
            }
        }
        if let Err(error) = write(path, &entries) {
            log(format!(
                "localStorage: could not write {}: {error:#}",
                path.display()
            ));
        }
        last_write = Instant::now();
        if !open {
            return;
        }
    }
}

impl Store {
    /// Opens the store and holds its exclusive lock until the writer has flushed the last changes.
    /// A file that cannot be read or parsed is left untouched and prevents the store from opening.
    pub fn open(path: PathBuf, log: impl Fn(String) + Send + 'static) -> Result<(Self, Entries)> {
        if storage_name_matches(&path, |name| name.ends_with(LOCK_SUFFIX)) {
            anyhow::bail!(
                "storage file name is reserved for locks: {}",
                path.display()
            );
        }
        let parent = parent(&path);
        fs::create_dir_all(parent)
            .with_context(|| format!("create storage directory {}", parent.display()))?;
        let lock = lock(&path)?;
        let entries = read(&path)?;
        let (changes, received) = mpsc::channel();
        let initial = entries.clone();
        let writer = std::thread::Builder::new()
            .name("storage".into())
            .spawn(move || {
                run(&path, initial, &received, &log);
                drop(lock);
            })
            .context("start storage writer")?;
        Ok((
            Self {
                changes: RefCell::new(Some(changes)),
                writer: RefCell::new(Some(writer)),
            },
            entries,
        ))
    }

    pub fn change(&self, change: Change) {
        if let Some(changes) = self.changes.borrow().as_ref() {
            let _ = changes.send(change);
        }
    }

    pub fn close(&self) -> Result<()> {
        self.changes.take();
        let mut writer = self.writer.take();
        join_until(
            &mut writer,
            Instant::now() + SHUTDOWN_TIMEOUT,
            "storage writer",
        )?;
        Ok(())
    }
}

impl Drop for Store {
    /// Writes the last changes and waits for the writer to finish.
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            eprintln!("{error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_reach_the_file_once_the_store_closes() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("threejsc-storage-{}", std::process::id()));
        let path = dir.join("localStorage.json");
        let _ = std::fs::remove_dir_all(&dir);
        let (store, entries) = Store::open(path.clone(), |_| {})?;
        assert!(entries.is_empty());
        for i in 0..1000 {
            store.change(Change::Set(format!("key{}", i % 10), i.to_string()));
        }
        store.change(Change::Remove("key0".into()));
        drop(store);
        let stored = read(&path)?;
        assert_eq!(stored.len(), 9);
        assert_eq!(stored.get("key9").map(String::as_str), Some("999"));
        let (store, entries) = Store::open(path.clone(), |_| {})?;
        assert_eq!(entries, stored);
        store.change(Change::Clear);
        drop(store);
        assert!(read(&path)?.is_empty());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn each_game_gets_its_own_file_that_survives_a_rebuild() {
        let root = Path::new(if cfg!(windows) { "C:/" } else { "/" });
        let home = root.join("app-data");
        let entry = root.join("games/gameA/dist/index.js");
        let a = default_path(&entry, &home);
        let b = default_path(&root.join("games/gameB/dist/index.js"), &home);
        assert_ne!(a, b, "two games built to dist share no file");
        assert_eq!(a, default_path(&entry, &home));
        #[cfg(windows)]
        assert_eq!(
            a,
            default_path(Path::new("c:\\games\\gameA\\dist\\index.js"), &home),
            "the same entry spelled another way"
        );
        let name = a
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(
            name.starts_with("dist-") && name.len() == "dist-".len() + 16,
            "{name}"
        );
        assert!(a.starts_with(home.join("threejsc")));
        assert_eq!(
            a.file_name().and_then(|name| name.to_str()),
            Some("localStorage.json")
        );
    }

    #[test]
    fn keys_keep_their_insertion_order_across_a_restart() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("threejsc-storage-order-{}", std::process::id()));
        let path = dir.join("localStorage.json");
        let _ = std::fs::remove_dir_all(&dir);
        let (store, entries) = Store::open(path.clone(), |_| {})?;
        assert!(entries.is_empty());
        for (key, value) in [("c", "3"), ("a", "1"), ("b", "2")] {
            store.change(Change::Set(key.into(), value.into()));
        }
        drop(store);
        let (store, entries) = Store::open(path.clone(), |_| {})?;
        let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["c", "a", "b"],
            "the file keeps the order the keys were set"
        );
        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_corrupt_file_is_preserved_and_reported() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("localStorage.json");
        let corrupt = b"{not json";
        fs::write(&path, corrupt)?;

        let Err(error) = Store::open(path.clone(), |_| {}) else {
            anyhow::bail!("opened a corrupt store");
        };
        assert_eq!(error.to_string(), format!("parse {}", path.display()));
        assert_eq!(fs::read(&path)?, corrupt);
        Ok(())
    }

    #[test]
    fn an_unreadable_storage_path_is_preserved_and_reported() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("localStorage.json");
        fs::create_dir(&path)?;
        let existing = path.join("keep");
        fs::write(&existing, b"existing data")?;

        let Err(error) = Store::open(path.clone(), |_| {}) else {
            anyhow::bail!("opened an unreadable store");
        };
        assert_eq!(error.to_string(), format!("read {}", path.display()));
        assert_eq!(fs::read(existing)?, b"existing data");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_not_an_absent_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("localStorage.json");
        let target = dir.path().join("absent.json");
        std::os::unix::fs::symlink(&target, &path)?;

        let Err(error) = Store::open(path.clone(), |_| {}) else {
            anyhow::bail!("opened a dangling symlink as a new store");
        };
        assert_eq!(error.to_string(), format!("read {}", path.display()));
        assert_eq!(fs::read_link(&path)?, target);
        Ok(())
    }

    #[test]
    fn only_one_writer_can_open_the_same_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("localStorage.json");
        let (store, _) = Store::open(path.clone(), |_| {})?;
        store.change(Change::Set("saved".into(), "value".into()));

        let Err(error) = Store::open(path.clone(), |_| {}) else {
            anyhow::bail!("opened a second writer");
        };
        assert_eq!(
            error.to_string(),
            format!("storage already in use: {}", path.display())
        );
        drop(store);
        let (_store, entries) = Store::open(path, |_| {})?;
        assert_eq!(entries.get("saved").map(String::as_str), Some("value"));
        Ok(())
    }

    #[test]
    fn a_lock_path_cannot_be_used_as_storage() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cookies = dir.path().join("cookies.json");
        let path = dir.path().join("cookies.json.lock");
        let Err(error) = Store::open(path.clone(), |_| {}) else {
            anyhow::bail!("opened a lock file as storage");
        };
        assert_eq!(
            error.to_string(),
            format!(
                "storage file name is reserved for locks: {}",
                path.display()
            )
        );
        assert!(!path.exists());
        let (_cookie_store, _) = Store::open(cookies, |_| {})?;
        assert_eq!(fs::metadata(path)?.len(), 0);
        Ok(())
    }

    #[test]
    fn a_failed_replacement_is_reported_and_cleans_up_the_temp_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("localStorage.json");
        let (logged, messages) = mpsc::channel();
        let (store, _) = Store::open(path.clone(), move |message| logged.send(message).unwrap())?;
        fs::create_dir(&path)?;

        store.change(Change::Set("key".into(), "value".into()));
        drop(store);

        assert!(messages.try_recv()?.starts_with(&format!(
            "localStorage: could not write {}:",
            path.display()
        )));
        assert!(path.is_dir());
        assert_eq!(
            fs::read_dir(dir.path())?.count(),
            2,
            "only the lock and destination remain"
        );
        Ok(())
    }
}
