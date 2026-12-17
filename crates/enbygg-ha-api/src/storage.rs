//! JSON files in `<config>/.storage`, in HA's envelope: `{"version", "minor_version", "key", "data"}`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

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
        fs::create_dir_all(&self.dir)?;
        let doc = json!({"version": 1, "minor_version": 1, "key": key, "data": data});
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
