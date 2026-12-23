//! Secret handling and credential storage.
//!
//! * [`SecretString`] never prints its value.
//! * [`CredentialStore`] is the storage abstraction: implement it on top of a system
//!   keyring or your own vault. [`FileStore`] and [`MemoryStore`] are provided.
//! * [`KeyPool`] rotates several API keys with cooldowns (generalized from zamsse
//!   `key_management.rs`, minus its database and `.env` coupling).

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;

use crate::error::{Error, Result};

/// A secret that cannot be printed or logged by accident.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Read the secret from an environment variable. Only called when you ask for it.
    pub fn from_env(name: &str) -> Option<Self> {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(Self)
    }

    /// The raw value. Keep it out of logs and error messages.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([redacted])")
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Opaque guard returned by [`CredentialStore::lock`]; the lock is released on drop.
pub type LockGuard = Box<dyn Send + Sync + 'static>;

/// Where an application keeps OAuth sessions. Keys are chosen by the bridge and include
/// the application id, so one store can safely serve several applications.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    /// Exclusive lock on `key` across tasks **and, if the backend allows, processes**.
    /// Held across a refresh-token exchange so a rotating token is never used twice.
    async fn lock(&self, key: &str) -> Result<LockGuard>;
    async fn load(&self, key: &str) -> Result<Option<Vec<u8>>>;
    async fn save(&self, key: &str, value: &[u8]) -> Result<()>;
    async fn delete(&self, key: &str) -> Result<()>;
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !name.starts_with('.')
}

/// In-process store. Useful for tests and short-lived tools; lock is per process only.
#[derive(Default, Clone)]
pub struct MemoryStore {
    inner: Arc<MemoryInner>,
}

#[derive(Default)]
struct MemoryInner {
    values: Mutex<HashMap<String, Vec<u8>>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl CredentialStore for MemoryStore {
    async fn lock(&self, key: &str) -> Result<LockGuard> {
        let mutex = self
            .inner
            .locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_owned())
            .or_default()
            .clone();
        Ok(Box::new(mutex.lock_owned().await))
    }
    async fn load(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .inner
            .values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned())
    }
    async fn save(&self, key: &str, value: &[u8]) -> Result<()> {
        self.inner
            .values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), value.to_vec());
        Ok(())
    }
    async fn delete(&self, key: &str) -> Result<()> {
        self.inner
            .values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        Ok(())
    }
}

/// Files under `<root>/<app_id>/`, directory `0700`, files `0600`, atomic replace,
/// cross-process lock through an OS file lock.
///
/// Extracted from zamsse `chatgpt/storage.rs` and parameterized by root and application.
/// Windows: files are not encrypted (it does not use DPAPI); supply a keyring-backed
/// [`CredentialStore`] there.
#[derive(Clone, Debug)]
pub struct FileStore {
    dir: PathBuf,
}

impl FileStore {
    /// `app_id` namespaces the directory so applications sharing `root` cannot read each other.
    pub fn new(root: impl AsRef<Path>, app_id: &str) -> Result<Self> {
        if !valid_name(app_id) {
            return Err(Error::Credential(
                "application id must be 1-64 characters of [A-Za-z0-9._-]".into(),
            ));
        }
        let dir = root.as_ref().join(app_id);
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(io_error)?;
        check_private(&dir, true)?;
        Ok(Self { dir })
    }

    fn path(&self, key: &str, suffix: &str) -> Result<PathBuf> {
        if !valid_name(key) {
            return Err(Error::Credential("invalid credential key".into()));
        }
        Ok(self.dir.join(format!("{key}{suffix}")))
    }
}

fn io_error(error: std::io::Error) -> Error {
    Error::Credential(format!("{:?}", error.kind()))
}

fn check_private(path: &Path, directory: bool) -> Result<()> {
    let metadata = path.symlink_metadata().map_err(io_error)?;
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err(Error::Credential(
            "credentials must live in a regular local file and directory".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 || (!directory && metadata.nlink() != 1) {
            return Err(Error::Credential(
                "credential storage must be private to the current user".into(),
            ));
        }
    }
    Ok(())
}

struct FileLock(#[allow(dead_code)] std::fs::File);

#[async_trait]
impl CredentialStore for FileStore {
    async fn lock(&self, key: &str) -> Result<LockGuard> {
        let path = self.path(key, ".lock")?;
        if path.symlink_metadata().is_ok() {
            check_private(&path, false)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path).map_err(io_error)?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match file.try_lock() {
                    Ok(()) => return Ok(()),
                    Err(std::fs::TryLockError::WouldBlock) => {
                        tokio::time::sleep(Duration::from_millis(25)).await
                    }
                    Err(std::fs::TryLockError::Error(error)) => return Err(io_error(error)),
                }
            }
        })
        .await
        .map_err(|_| Error::Credential("credentials are busy".into()))??;
        Ok(Box::new(FileLock(file)))
    }

    async fn load(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let path = self.path(key, "")?;
        match path.symlink_metadata() {
            Ok(_) => check_private(&path, false)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(error)),
        }
        std::fs::read(path).map(Some).map_err(io_error)
    }

    async fn save(&self, key: &str, value: &[u8]) -> Result<()> {
        use std::io::Write;
        let target = self.path(key, "")?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let temporary = self
            .dir
            .join(format!(".{key}.{}.{nanos}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let result = (|| {
            let mut file = options.open(&temporary)?;
            file.write_all(value)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &target)?;
            #[cfg(unix)]
            std::fs::File::open(&self.dir).and_then(|d| d.sync_all())?;
            Ok::<(), std::io::Error>(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.map_err(io_error)
    }

    async fn delete(&self, key: &str) -> Result<()> {
        match std::fs::remove_file(self.path(key, "")?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(error)),
        }
    }
}

/// Round-robin over several API keys, skipping keys in cooldown or marked dead.
pub struct KeyPool {
    entries: Mutex<Vec<PoolEntry>>,
}

struct PoolEntry {
    key: SecretString,
    until: Option<Instant>,
    dead: bool,
    last_used: Option<Instant>,
}

impl KeyPool {
    pub fn new(keys: impl IntoIterator<Item = SecretString>) -> Self {
        let entries = keys
            .into_iter()
            .filter(|k| !k.is_empty())
            .map(|key| PoolEntry {
                key,
                until: None,
                dead: false,
                last_used: None,
            })
            .collect();
        Self {
            entries: Mutex::new(entries),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Least recently used usable key not in `exclude`.
    pub fn pick(&self, exclude: &[usize]) -> Option<(usize, SecretString)> {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let index = entries
            .iter()
            .enumerate()
            .filter(|(i, e)| !e.dead && !exclude.contains(i) && e.until.is_none_or(|t| t <= now))
            .min_by_key(|(_, e)| e.last_used)?
            .0;
        entries[index].last_used = Some(now);
        Some((index, entries[index].key.clone()))
    }

    pub fn cooldown(&self, index: usize, duration: Duration) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(index)
        {
            entry.until = Some(Instant::now() + duration);
        }
    }

    pub fn mark_dead(&self, index: usize) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(index)
        {
            entry.dead = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_do_not_debug_print() {
        let secret = SecretString::new("sk-very-secret");
        assert!(!format!("{secret:?}").contains("very-secret"));
        assert_eq!(secret.expose(), "sk-very-secret");
    }

    #[tokio::test]
    async fn file_store_round_trips_privately_and_isolates_applications() {
        let root = tempfile::tempdir().unwrap();
        let first = FileStore::new(root.path(), "app-one").unwrap();
        let second = FileStore::new(root.path(), "app-two").unwrap();
        first.save("chatgpt", b"one").await.unwrap();
        assert_eq!(
            first.load("chatgpt").await.unwrap().as_deref(),
            Some(&b"one"[..])
        );
        assert_eq!(second.load("chatgpt").await.unwrap(), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&root.path().join("app-one")), 0o700);
            assert_eq!(mode(&root.path().join("app-one/chatgpt")), 0o600);
        }
        first.delete("chatgpt").await.unwrap();
        assert_eq!(first.load("chatgpt").await.unwrap(), None);
        assert!(FileStore::new(root.path(), "../escape").is_err());
        assert!(first.load("../x").await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_store_rejects_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let store = FileStore::new(root.path(), "app").unwrap();
        store.save("k", b"v").await.unwrap();
        std::fs::set_permissions(
            root.path().join("app/k"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(store.load("k").await.is_err());
    }

    #[tokio::test]
    async fn locks_serialize_holders() {
        let root = tempfile::tempdir().unwrap();
        let file = FileStore::new(root.path(), "app").unwrap();
        for store in [
            Arc::new(file) as Arc<dyn CredentialStore>,
            Arc::new(MemoryStore::new()),
        ] {
            let guard = store.lock("k").await.unwrap();
            let contender = {
                let store = store.clone();
                tokio::spawn(async move { store.lock("k").await.map(|_| ()) })
            };
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(!contender.is_finished());
            drop(guard);
            contender.await.unwrap().unwrap();
        }
    }

    #[test]
    fn key_pool_rotates_and_skips_cooling_or_dead_keys() {
        let pool = KeyPool::new(["a", "b", "c"].map(SecretString::from));
        let (first, _) = pool.pick(&[]).unwrap();
        let (second, _) = pool.pick(&[]).unwrap();
        assert_ne!(first, second);
        pool.cooldown(first, Duration::from_secs(60));
        pool.mark_dead(second);
        let (third, _) = pool.pick(&[]).unwrap();
        assert!(third != first && third != second);
        assert!(pool.pick(&[third]).is_none());
    }
}
