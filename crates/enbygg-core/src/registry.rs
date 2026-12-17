//! Entity registry: stable `entity_id`s for `(platform, unique_id)` and user overrides.
//!
//! In memory in M0; persisted in HA's `.storage/core.entity_registry` format in M1.

use std::collections::{BTreeMap, HashMap};

use parking_lot::RwLock;
use serde_json::{Map, Value, json};

use crate::entity_id::{EntityId, InvalidEntityId};
use crate::ids::random_hex;
use crate::time::Timestamp;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityCategory {
    Config,
    Diagnostic,
}

impl EntityCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            EntityCategory::Config => "config",
            EntityCategory::Diagnostic => "diagnostic",
        }
    }

    /// The index used by `list_for_display` (`entity_categories` maps it back).
    fn index(self) -> u8 {
        match self {
            EntityCategory::Config => 0,
            EntityCategory::Diagnostic => 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EntityEntry {
    pub id: String,
    pub entity_id: EntityId,
    pub unique_id: String,
    pub platform: String,
    /// Set by the user; overrides `original_name`.
    pub name: Option<String>,
    pub original_name: Option<String>,
    /// Set by the user; overrides `original_icon`.
    pub icon: Option<String>,
    pub original_icon: Option<String>,
    pub device_class: Option<String>,
    pub entity_category: Option<EntityCategory>,
    pub device_id: Option<String>,
    pub area_id: Option<String>,
    pub disabled: bool,
    pub hidden: bool,
    pub created_at: Timestamp,
    pub modified_at: Timestamp,
}

impl EntityEntry {
    /// `RegistryEntry.as_partial_dict` (`config/entity_registry/list`).
    pub fn to_json(&self) -> Value {
        json!({
            "area_id": self.area_id,
            "categories": {},
            "config_entry_id": null,
            "config_subentry_id": null,
            "created_at": self.created_at.as_secs_f64(),
            "device_id": self.device_id,
            "disabled_by": if self.disabled { Some("user") } else { None },
            "entity_category": self.entity_category.map(EntityCategory::as_str),
            "entity_id": self.entity_id,
            "has_entity_name": false,
            "hidden_by": if self.hidden { Some("user") } else { None },
            "icon": self.icon,
            "id": self.id,
            "labels": [],
            "modified_at": self.modified_at.as_secs_f64(),
            "name": self.name,
            "options": {},
            "original_name": self.original_name,
            "platform": self.platform,
            "translation_key": null,
            "unique_id": self.unique_id,
        })
    }

    /// The short form in `config/entity_registry/list_for_display`.
    pub fn to_display_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("ei".into(), self.entity_id.as_str().into());
        m.insert("pl".into(), self.platform.clone().into());
        m.insert("lb".into(), json!([]));
        if let Some(n) = self.name.as_ref().or(self.original_name.as_ref()) {
            m.insert("en".into(), n.clone().into());
        }
        if let Some(d) = &self.device_id {
            m.insert("di".into(), d.clone().into());
        }
        if let Some(a) = &self.area_id {
            m.insert("ai".into(), a.clone().into());
        }
        if let Some(i) = &self.icon {
            m.insert("ic".into(), i.clone().into());
        }
        if let Some(c) = self.entity_category {
            m.insert("ec".into(), c.index().into());
        }
        if self.hidden {
            m.insert("hb".into(), true.into());
        }
        Value::Object(m)
    }
}

/// What an integration tells the registry about a new entity.
#[derive(Debug, Clone, Default)]
pub struct NewEntry {
    pub platform: String,
    pub unique_id: String,
    pub original_name: Option<String>,
    pub original_icon: Option<String>,
    pub device_class: Option<String>,
    pub entity_category: Option<EntityCategory>,
}

#[derive(Default)]
pub struct EntityRegistry {
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    entries: BTreeMap<EntityId, EntityEntry>,
    /// `(domain, platform, unique_id)` → entity id.
    by_unique: HashMap<(String, String, String), EntityId>,
}

impl EntityRegistry {
    /// The entity id for `(domain, platform, unique_id)`, creating an entry when new.
    /// A new id is `domain.slug(suggested)`, with `_2`, `_3`… appended while `taken` says it is
    /// in use (by a state without a registry entry, for example).
    pub fn get_or_create(
        &self,
        domain: &str,
        new: NewEntry,
        suggested_object_id: &str,
        taken: impl Fn(&str) -> bool,
    ) -> Result<EntityId, InvalidEntityId> {
        let key = (
            domain.to_string(),
            new.platform.clone(),
            new.unique_id.clone(),
        );
        let mut inner = self.inner.write();
        if let Some(id) = inner.by_unique.get(&key) {
            return Ok(id.clone());
        }
        let entity_id = free_entity_id(domain, suggested_object_id, |id| {
            inner.entries.contains_key(id) || taken(id)
        })?;
        let now = Timestamp::now();
        let entry = EntityEntry {
            id: random_hex(16),
            entity_id: entity_id.clone(),
            unique_id: new.unique_id,
            platform: new.platform,
            name: None,
            original_name: new.original_name,
            icon: None,
            original_icon: new.original_icon,
            device_class: new.device_class,
            entity_category: new.entity_category,
            device_id: None,
            area_id: None,
            disabled: false,
            hidden: false,
            created_at: now,
            modified_at: now,
        };
        inner.entries.insert(entity_id.clone(), entry);
        inner.by_unique.insert(key, entity_id.clone());
        Ok(entity_id)
    }

    pub fn get(&self, entity_id: &str) -> Option<EntityEntry> {
        self.inner.read().entries.get(entity_id).cloned()
    }

    pub fn contains(&self, entity_id: &str) -> bool {
        self.inner.read().entries.contains_key(entity_id)
    }

    pub fn list(&self) -> Vec<EntityEntry> {
        self.inner.read().entries.values().cloned().collect()
    }

    /// `config/entity_registry/list_for_display`.
    pub fn list_for_display(&self) -> Value {
        let entities: Vec<Value> = self
            .inner
            .read()
            .entries
            .values()
            .map(EntityEntry::to_display_json)
            .collect();
        json!({
            "entity_categories": {"0": "config", "1": "diagnostic"},
            "entities": entities,
        })
    }
}

/// The first free id among `domain.slug`, `domain.slug_2`, `domain.slug_3`, …
pub fn free_entity_id(
    domain: &str,
    suggested_object_id: &str,
    taken: impl Fn(&str) -> bool,
) -> Result<EntityId, InvalidEntityId> {
    let base = EntityId::from_parts(domain, suggested_object_id)?;
    if !taken(base.as_str()) {
        return Ok(base);
    }
    let mut n = 2u32;
    loop {
        let candidate = EntityId::parse(&format!("{base}_{n}"))?;
        if !taken(candidate.as_str()) {
            return Ok(candidate);
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(unique: &str) -> NewEntry {
        NewEntry {
            platform: "demo".into(),
            unique_id: unique.into(),
            original_name: Some("Kitchen".into()),
            ..Default::default()
        }
    }

    #[test]
    fn stable_ids_and_collisions() {
        let reg = EntityRegistry::default();
        let a = reg
            .get_or_create("light", new("a"), "Kitchen", |_| false)
            .unwrap();
        assert_eq!(a.as_str(), "light.kitchen");
        // Same unique id → same entity id.
        let again = reg
            .get_or_create("light", new("a"), "Other", |_| false)
            .unwrap();
        assert_eq!(again, a);
        // Another unique id with the same name gets a suffix.
        let b = reg
            .get_or_create("light", new("b"), "Kitchen", |_| false)
            .unwrap();
        assert_eq!(b.as_str(), "light.kitchen_2");
        // Ids taken outside the registry are skipped too.
        let c = reg
            .get_or_create("light", new("c"), "Kitchen", |id| id == "light.kitchen_3")
            .unwrap();
        assert_eq!(c.as_str(), "light.kitchen_4");
    }

    #[test]
    fn display_form() {
        let reg = EntityRegistry::default();
        reg.get_or_create("light", new("a"), "Kitchen", |_| false)
            .unwrap();
        assert_eq!(
            reg.list_for_display()["entities"][0],
            json!({"ei": "light.kitchen", "pl": "demo", "lb": [], "en": "Kitchen"})
        );
    }
}
