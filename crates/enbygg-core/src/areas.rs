//! Area registry: the rooms of the home (`core.area_registry` in HA's `.storage` format).
//!
//! Entities and devices point at an area by id; the dashboard groups by it, service calls can
//! target it, and rules can name it ("kitchen lights").

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::RwLock;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::entity_id::slugify;
use crate::storage::Dirty;
use crate::time::Timestamp;

pub const STORAGE_KEY: &str = "core.area_registry";
const VERSION: (u32, u32) = (1, 9);

#[derive(Debug, Clone, PartialEq)]
pub struct Area {
    pub area_id: String,
    pub name: String,
    pub icon: Option<String>,
    pub picture: Option<String>,
    pub floor_id: Option<String>,
    pub aliases: Vec<String>,
    pub labels: Vec<String>,
    pub humidity_entity_id: Option<String>,
    pub temperature_entity_id: Option<String>,
    pub created_at: Timestamp,
    pub modified_at: Timestamp,
}

impl Area {
    /// `config/area_registry/list` and the other area commands' answers.
    pub fn to_json(&self) -> Value {
        json!({
            "aliases": self.aliases,
            "area_id": self.area_id,
            "created_at": self.created_at.as_secs_f64(),
            "floor_id": self.floor_id,
            "humidity_entity_id": self.humidity_entity_id,
            "icon": self.icon,
            "labels": self.labels,
            "modified_at": self.modified_at.as_secs_f64(),
            "name": self.name,
            "picture": self.picture,
            "temperature_entity_id": self.temperature_entity_id,
        })
    }

    fn to_storage(&self) -> Value {
        json!({
            "aliases": self.aliases,
            "floor_id": self.floor_id,
            "humidity_entity_id": self.humidity_entity_id,
            "icon": self.icon,
            "id": self.area_id,
            "labels": self.labels,
            "name": self.name,
            "picture": self.picture,
            "temperature_entity_id": self.temperature_entity_id,
            "created_at": self.created_at.to_iso(),
            "modified_at": self.modified_at.to_iso(),
        })
    }

    fn from_storage(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let list = |k: &str| -> Vec<String> {
            v.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let t = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .and_then(Timestamp::parse_iso)
                .unwrap_or_default()
        };
        Some(Self {
            area_id: s("id")?,
            name: s("name")?,
            icon: s("icon"),
            picture: s("picture"),
            floor_id: s("floor_id"),
            aliases: list("aliases"),
            labels: list("labels"),
            humidity_entity_id: s("humidity_entity_id"),
            temperature_entity_id: s("temperature_entity_id"),
            created_at: t("created_at"),
            modified_at: t("modified_at"),
        })
    }
}

/// The fields a create or update sets; `None` leaves a field as it is, `Some(None)` clears it.
#[derive(Debug, Clone, Default)]
pub struct AreaPatch {
    pub name: Option<String>,
    pub icon: Option<Option<String>>,
    pub picture: Option<Option<String>>,
    pub floor_id: Option<Option<String>>,
    pub aliases: Option<Vec<String>>,
    pub labels: Option<Vec<String>>,
    pub humidity_entity_id: Option<Option<String>>,
    pub temperature_entity_id: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AreaError {
    NotFound,
    /// HA's message, shown by the frontend as is.
    NameInUse(String),
    EmptyName,
}

impl std::fmt::Display for AreaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AreaError::NotFound => f.write_str("Area ID doesn't exist"),
            AreaError::NameInUse(name) => write!(f, "The name {name} is already in use"),
            AreaError::EmptyName => f.write_str("The name can't be empty"),
        }
    }
}

pub struct AreaRegistry {
    areas: RwLock<BTreeMap<String, Area>>,
    pub(crate) dirty: Dirty,
}

impl AreaRegistry {
    pub(crate) fn new(wake: Arc<Notify>) -> Self {
        Self {
            areas: RwLock::new(BTreeMap::new()),
            dirty: Dirty::new(wake),
        }
    }

    pub fn list(&self) -> Vec<Area> {
        let mut v: Vec<Area> = self.areas.read().values().cloned().collect();
        v.sort_by_key(|a| a.created_at);
        v
    }

    pub fn get(&self, area_id: &str) -> Option<Area> {
        self.areas.read().get(area_id).cloned()
    }

    /// An area by id, name or alias, case ignored.
    pub fn find(&self, name_or_id: &str) -> Option<Area> {
        let areas = self.areas.read();
        if let Some(a) = areas.get(name_or_id) {
            return Some(a.clone());
        }
        let wanted = name_or_id.to_lowercase();
        areas
            .values()
            .find(|a| {
                a.name.to_lowercase() == wanted
                    || a.aliases.iter().any(|x| x.to_lowercase() == wanted)
            })
            .cloned()
    }

    pub fn create(&self, name: &str, patch: AreaPatch) -> Result<Area, AreaError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AreaError::EmptyName);
        }
        let mut areas = self.areas.write();
        if areas.values().any(|a| same_name(&a.name, name)) {
            return Err(AreaError::NameInUse(name.to_string()));
        }
        let base = match slugify(name) {
            s if s.is_empty() => "area".to_string(),
            s => s,
        };
        let mut area_id = base.clone();
        let mut n = 2;
        while areas.contains_key(&area_id) {
            area_id = format!("{base}_{n}");
            n += 1;
        }
        let now = Timestamp::now();
        let mut area = Area {
            area_id: area_id.clone(),
            name: name.to_string(),
            icon: None,
            picture: None,
            floor_id: None,
            aliases: Vec::new(),
            labels: Vec::new(),
            humidity_entity_id: None,
            temperature_entity_id: None,
            created_at: now,
            modified_at: now,
        };
        apply(&mut area, patch);
        areas.insert(area_id, area.clone());
        drop(areas);
        self.dirty.mark();
        Ok(area)
    }

    /// The area named `name`, created when missing: how a device's suggested room becomes an
    /// area.
    pub fn get_or_create(&self, name: &str) -> Result<Area, AreaError> {
        if let Some(a) = self.find(name) {
            return Ok(a);
        }
        self.create(name, AreaPatch::default())
    }

    pub fn update(&self, area_id: &str, mut patch: AreaPatch) -> Result<Area, AreaError> {
        let mut areas = self.areas.write();
        if let Some(name) = &patch.name {
            let name = name.trim();
            if name.is_empty() {
                return Err(AreaError::EmptyName);
            }
            if areas
                .values()
                .any(|a| a.area_id != area_id && same_name(&a.name, name))
            {
                return Err(AreaError::NameInUse(name.to_string()));
            }
            patch.name = Some(name.to_string());
        }
        let area = areas.get_mut(area_id).ok_or(AreaError::NotFound)?;
        let before = area.clone();
        apply(area, patch);
        if *area != before {
            area.modified_at = Timestamp::now();
            self.dirty.mark();
        }
        Ok(area.clone())
    }

    /// Remove an area. The caller clears references to it (entities, devices).
    pub fn delete(&self, area_id: &str) -> Result<Area, AreaError> {
        let removed = self
            .areas
            .write()
            .remove(area_id)
            .ok_or(AreaError::NotFound)?;
        self.dirty.mark();
        Ok(removed)
    }

    pub(crate) fn load(&self, data: &Value) {
        let mut areas = self.areas.write();
        for v in data
            .get("areas")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(a) = Area::from_storage(v) {
                areas.insert(a.area_id.clone(), a);
            }
        }
    }

    pub(crate) fn storage(&self) -> (u32, u32, Value) {
        let areas: Vec<Value> = self.list().iter().map(Area::to_storage).collect();
        (VERSION.0, VERSION.1, json!({ "areas": areas }))
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn apply(area: &mut Area, p: AreaPatch) {
    if let Some(v) = p.name {
        area.name = v;
    }
    if let Some(v) = p.icon {
        area.icon = v;
    }
    if let Some(v) = p.picture {
        area.picture = v;
    }
    if let Some(v) = p.floor_id {
        area.floor_id = v;
    }
    if let Some(v) = p.aliases {
        area.aliases = v;
    }
    if let Some(v) = p.labels {
        area.labels = v;
    }
    if let Some(v) = p.humidity_entity_id {
        area.humidity_entity_id = v;
    }
    if let Some(v) = p.temperature_entity_id {
        area.temperature_entity_id = v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg() -> AreaRegistry {
        AreaRegistry::new(Arc::new(Notify::new()))
    }

    #[test]
    fn create_find_update_delete() {
        let r = reg();
        let kok = r.create("Kök", AreaPatch::default()).unwrap();
        assert_eq!(kok.area_id, "kok");
        assert!(r.dirty.take());
        assert_eq!(
            r.create("kök ", AreaPatch::default()),
            Err(AreaError::NameInUse("kök".into()))
        );
        assert_eq!(r.find("KÖK").unwrap().area_id, "kok");
        let up = r
            .update(
                "kok",
                AreaPatch {
                    aliases: Some(vec!["Kitchen".into()]),
                    icon: Some(Some("mdi:stove".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(up.icon.as_deref(), Some("mdi:stove"));
        assert_eq!(r.find("kitchen").unwrap().area_id, "kok");
        assert_eq!(r.get_or_create("Kitchen").unwrap().area_id, "kok");
        assert_eq!(r.get_or_create("Hall").unwrap().area_id, "hall");
        r.delete("kok").unwrap();
        assert_eq!(r.delete("kok"), Err(AreaError::NotFound));
    }

    #[test]
    fn storage_round_trip() {
        let r = reg();
        r.create("Living Room", AreaPatch::default()).unwrap();
        r.create("Hall", AreaPatch::default()).unwrap();
        let (_, _, data) = r.storage();
        assert_eq!(data["areas"][0]["id"], "living_room");
        let again = reg();
        again.load(&data);
        assert_eq!(again.list(), r.list());
    }
}
