//! JSON files in `<config>/.storage`, in HA's envelope: `{"version", "minor_version", "key", "data"}`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            dir: config_dir.join(".storage"),
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(key)
    }

    /// The `data` of a stored key, or `None` when missing or unreadable (logged).
    pub fn load(&self, key: &str) -> Option<Value> {
        let path = self.path(key);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => {
                tracing::warn!("cannot read {}: {e}", path.display());
                return None;
            }
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(mut v) => Some(v.get_mut("data").map(Value::take).unwrap_or(Value::Null)),
            Err(e) => {
                tracing::warn!("ignoring corrupt {}: {e}", path.display());
                None
            }
        }
    }

    /// Write atomically (temp file, then rename), readable only by us.
    pub fn save(&self, key: &str, data: &Value) -> io::Result<()> {
        self.save_versioned(key, 1, 1, data)
    }

    /// [`Store::save`] with the schema version HA expects for this key, so HA can read the
    /// file too.
    pub fn save_versioned(
        &self,
        key: &str,
        version: u32,
        minor_version: u32,
        data: &Value,
    ) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let doc =
            json!({"version": version, "minor_version": minor_version, "key": key, "data": data});
        let text = serde_json::to_string_pretty(&doc).map_err(io::Error::other)?;
        let path = self.path(key);
        let tmp = self.dir.join(format!(".{key}.tmp"));
        {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)
    }

    pub fn remove(&self, key: &str) -> io::Result<()> {
        match fs::remove_file(self.path(key)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Delayed saving for data that changes in bursts (registries while integrations start).
/// The owner calls [`Dirty::mark`]; a writer task waits for [`Dirty::changed`], lets the burst
/// settle, then saves what is marked.
#[derive(Default)]
pub struct Dirty {
    flag: AtomicBool,
    wake: Arc<Notify>,
}

impl Dirty {
    /// Shares one wake-up with other [`Dirty`]s, so one writer task serves them all.
    pub fn new(wake: Arc<Notify>) -> Self {
        Self {
            flag: AtomicBool::new(false),
            wake,
        }
    }

    pub fn mark(&self) {
        self.flag.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// Clear the mark, returning whether it was set.
    pub fn take(&self) -> bool {
        self.flag.swap(false, Ordering::AcqRel)
    }

    pub async fn changed(&self) {
        self.wake.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        assert!(store.load("x").is_none());
        store.save("x", &json!({"a": 1})).unwrap();
        assert_eq!(store.load("x"), Some(json!({"a": 1})));
        let raw: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join(".storage/x")).unwrap())
                .unwrap();
        assert_eq!(raw["key"], "x");
        store.remove("x").unwrap();
        store.remove("x").unwrap();
        assert!(store.load("x").is_none());
    }
}
