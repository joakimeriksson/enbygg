//! Frontend-owned data the backend stores for it: per-user and system `frontend/*_data`, and the
//! storage-mode lovelace dashboard.

use std::collections::HashMap;

use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::sync::broadcast;

use crate::storage::Store;

/// A change to frontend data: `(scope, key)`; scope is a user id, or `None` for system data.
pub type DataChange = (Option<String>, String);

pub struct FrontendData {
    store: Store,
    /// Loaded scopes; `""` is system data.
    cache: Mutex<HashMap<String, Map<String, Value>>>,
    changes: broadcast::Sender<DataChange>,
}

fn store_key(scope: Option<&str>) -> String {
    match scope {
        Some(user) => format!("frontend.user_data_{user}"),
        None => "frontend.system_data".to_string(),
    }
}

impl FrontendData {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            cache: Mutex::new(HashMap::new()),
            changes: broadcast::channel(64).0,
        }
    }

    fn with_scope<R>(
        &self,
        scope: Option<&str>,
        f: impl FnOnce(&mut Map<String, Value>) -> R,
    ) -> R {
        let mut cache = self.cache.lock();
        let entry = cache
            .entry(scope.unwrap_or_default().to_string())
            .or_insert_with(|| match self.store.load(&store_key(scope)) {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            });
        f(entry)
    }

    /// One key's value (`null` when unset), or the whole scope when `key` is `None`.
    pub fn get(&self, scope: Option<&str>, key: Option<&str>) -> Value {
        self.with_scope(scope, |m| match key {
            Some(k) => m.get(k).cloned().unwrap_or(Value::Null),
            None => Value::Object(m.clone()),
        })
    }

    pub fn set(&self, scope: Option<&str>, key: &str, value: Value) -> std::io::Result<()> {
        let snapshot = self.with_scope(scope, |m| {
            m.insert(key.to_string(), value);
            Value::Object(m.clone())
        });
        self.store.save(&store_key(scope), &snapshot)?;
        let _ = self
            .changes
            .send((scope.map(str::to_string), key.to_string()));
        Ok(())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DataChange> {
        self.changes.subscribe()
    }
}

/// The default (storage mode) dashboard.
pub struct Lovelace {
    store: Store,
    config: Mutex<Option<Value>>,
}

const LOVELACE_KEY: &str = "lovelace";

impl Lovelace {
    pub fn load(store: Store) -> Self {
        let config = store
            .load(LOVELACE_KEY)
            .and_then(|mut d| d.get_mut("config").map(Value::take));
        Self {
            store,
            config: Mutex::new(config),
        }
    }

    pub fn config(&self) -> Option<Value> {
        self.config.lock().clone()
    }

    pub fn save(&self, config: Value) -> std::io::Result<()> {
        self.store
            .save(LOVELACE_KEY, &serde_json::json!({ "config": config }))?;
        *self.config.lock() = Some(config);
        Ok(())
    }

    pub fn delete(&self) -> std::io::Result<()> {
        self.store.remove(LOVELACE_KEY)?;
        *self.config.lock() = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_data_persists_and_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let data = FrontendData::new(Store::new(dir.path()));
        let mut rx = data.subscribe();
        assert_eq!(data.get(Some("u1"), Some("core")), Value::Null);
        data.set(Some("u1"), "core", json!({"x": 1})).unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            (Some("u1".to_string()), "core".to_string())
        );
        assert_eq!(data.get(Some("u1"), None), json!({"core": {"x": 1}}));
        // System data is separate.
        assert_eq!(data.get(None, Some("core")), Value::Null);
        let reloaded = FrontendData::new(Store::new(dir.path()));
        assert_eq!(reloaded.get(Some("u1"), Some("core")), json!({"x": 1}));
    }

    #[test]
    fn lovelace_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let l = Lovelace::load(Store::new(dir.path()));
        assert!(l.config().is_none());
        l.save(json!({"views": []})).unwrap();
        assert_eq!(
            Lovelace::load(Store::new(dir.path())).config(),
            Some(json!({"views": []}))
        );
        l.delete().unwrap();
        assert!(Lovelace::load(Store::new(dir.path())).config().is_none());
    }
}
