//! The model's finished work kept on disk, so the same diff is not split or
//! graphed twice.
//!
//! Each review is its own process, so a cache is a directory of small JSON
//! files, one per answer, named by a hash of everything that shaped it. A
//! file's modified time is when it was last used, and saving drops the oldest
//! past [`CAPACITY`]. Nothing here is worth failing a review over: whatever
//! goes wrong is a miss, or an answer that is not remembered.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

/// Answers of one kind kept before the least recently used is dropped.
const CAPACITY: usize = 20;

/// The key for an answer shaped by `parts`. Each is prefixed with its length, so
/// text moving from one part to the next changes the key.
pub fn key(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug, Clone)]
pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    /// The user's cached splits, or `None` with no home to keep them in.
    pub fn splits() -> Option<Self> {
        Self::open("splits")
    }

    /// The user's cached data-flow graphs, kept apart from the splits so that
    /// neither pushes the other out.
    pub fn graphs() -> Option<Self> {
        Self::open("graphs")
    }

    fn open(kind: &str) -> Option<Self> {
        let root = env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".cache")))?;
        Some(Self::at(root.join("diffreview").join(kind)))
    }

    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// The answer saved under `key`, now the most recently used. The caller
    /// checks that it still makes sense for the diff.
    pub fn load<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let path = self.path(key);
        let value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
        let _ = fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()));
        Some(value)
    }

    /// Remember an answer, or don't: a failed write only costs a repeat call.
    pub fn store<T: Serialize>(&self, key: &str, value: &T) {
        let _ = self.write(key, value);
    }

    fn write<T: Serialize>(&self, key: &str, value: &T) -> io::Result<()> {
        create_private_dir(&self.dir)?;
        // Renamed into place, so another review never reads half a file. On
        // Unix `tempfile` makes it readable only by the user.
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(&serde_json::to_vec(value)?)?;
        file.persist(self.path(key))?;
        self.evict()
    }

    fn evict(&self) -> io::Result<()> {
        let mut entries: Vec<(SystemTime, PathBuf)> = fs::read_dir(&self.dir)?
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
            .collect();
        entries.sort_by(|a, b| b.cmp(a));
        for (_, path) in entries.into_iter().skip(CAPACITY) {
            // Another review may have dropped it already.
            let _ = fs::remove_file(path);
        }
        Ok(())
    }
}

/// Answers describe private code, so the directory is the user's alone.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn cache() -> (tempfile::TempDir, Cache) {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::at(root.path().join("diffreview/splits"));
        (root, cache)
    }

    fn load(cache: &Cache, key: &str) -> Option<String> {
        cache.load(key)
    }

    /// Pretend an entry was last used `minutes` ago.
    fn age(cache: &Cache, key: &str, minutes: u64) {
        fs::File::options()
            .write(true)
            .open(cache.path(key))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(minutes * 60))
            .unwrap();
    }

    #[test]
    fn a_stored_answer_comes_back() {
        let (_root, cache) = cache();
        assert_eq!(load(&cache, "k"), None);
        cache.store("k", &"one");
        assert_eq!(load(&cache, "k").as_deref(), Some("one"));
        cache.store("k", &"two");
        assert_eq!(load(&cache, "k").as_deref(), Some("two"));
    }

    #[test]
    fn keys_depend_on_every_part_and_where_it_ends() {
        assert_eq!(key(&["ab", "c"]), key(&["ab", "c"]));
        assert_ne!(key(&["ab", "c"]), key(&["a", "bc"]));
        assert_ne!(key(&["ab", "c"]), key(&["ab", "d"]));
    }

    #[test]
    fn the_least_recently_used_answer_is_dropped() {
        let (_root, cache) = cache();
        for index in 0..CAPACITY {
            let key = format!("k{index}");
            cache.store(&key, &"x");
            age(&cache, &key, 100 - index as u64);
        }
        // Using the oldest saves it; the next oldest goes instead.
        assert!(load(&cache, "k0").is_some());
        cache.store("new", &"x");
        assert_eq!(fs::read_dir(&cache.dir).unwrap().count(), CAPACITY);
        assert!(load(&cache, "k0").is_some());
        assert!(load(&cache, "k1").is_none());
        assert!(load(&cache, "k2").is_some());
        assert!(load(&cache, "new").is_some());
    }

    #[test]
    fn a_corrupt_entry_is_a_miss() {
        let (_root, cache) = cache();
        cache.store("k", &"x");
        fs::write(cache.path("k"), "{ not json").unwrap();
        assert_eq!(load(&cache, "k"), None);
    }

    #[test]
    fn an_unwritable_cache_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        fs::write(&file, "").unwrap();
        Cache::at(file.join("splits")).store("k", &"x");
    }

    #[cfg(unix)]
    #[test]
    fn entries_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_root, cache) = cache();
        cache.store("k", &"x");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&cache.dir), 0o700);
        assert_eq!(mode(&cache.path("k")), 0o600);
    }
}
