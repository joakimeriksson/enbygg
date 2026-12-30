//! Entity registry: stable `entity_id`s for `(platform, unique_id)` and user overrides (name,
//! icon, area, hidden, disabled), saved in HA's `.storage/core.entity_registry` format.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use parking_lot::RwLock;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use crate::entity_id::{EntityId, InvalidEntityId};
use crate::ids::random_hex;
use crate::storage::Dirty;
use crate::time::Timestamp;

pub const STORAGE_KEY: &str = "core.entity_registry";
const VERSION: (u32, u32) = (1, 18);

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

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "config" => Some(EntityCategory::Config),
            "diagnostic" => Some(EntityCategory::Diagnostic),
            _ => None,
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

#[derive(Debug, Clone, PartialEq)]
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
    /// Set by the user; overrides `original_device_class`.
    pub device_class: Option<String>,
    pub original_device_class: Option<String>,
    pub entity_category: Option<EntityCategory>,
    pub device_id: Option<String>,
    pub area_id: Option<String>,
    pub disabled: bool,
    pub hidden: bool,
    pub created_at: Timestamp,
    pub modified_at: Timestamp,
}

impl EntityEntry {
    pub fn domain(&self) -> &str {
        self.entity_id.domain()
    }

    /// The user changed it: renamed it, gave it an icon, class or area, or hid or disabled it.
    /// An integration that no longer needs such an entry leaves it (unavailable) for the user
    /// to delete, rather than throwing their changes away.
    pub fn customised(&self) -> bool {
        self.name.is_some()
            || self.icon.is_some()
            || self.device_class.is_some()
            || self.area_id.is_some()
            || self.disabled
            || self.hidden
    }

    /// The name shown: the user's, else the integration's.
    pub fn display_name(&self) -> Option<&str> {
        self.name.as_deref().or(self.original_name.as_deref())
    }

    pub fn effective_icon(&self) -> Option<&str> {
        self.icon.as_deref().or(self.original_icon.as_deref())
    }

    pub fn effective_device_class(&self) -> Option<&str> {
        self.device_class
            .as_deref()
            .or(self.original_device_class.as_deref())
    }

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

    /// `RegistryEntry.extended_dict` (`config/entity_registry/get`, `update`).
    pub fn to_extended_json(&self) -> Value {
        let mut v = self.to_json();
        v["aliases"] = json!([]);
        v["capabilities"] = Value::Null;
        v["device_class"] = json!(self.device_class);
        v["original_device_class"] = json!(self.original_device_class);
        v["original_icon"] = json!(self.original_icon);
        v
    }

    fn to_storage(&self) -> Value {
        json!({
            "aliases": [],
            "area_id": self.area_id,
            "categories": {},
            "capabilities": null,
            "config_entry_id": null,
            "config_subentry_id": null,
            "created_at": self.created_at.to_iso(),
            "device_class": self.device_class,
            "device_id": self.device_id,
            "disabled_by": if self.disabled { Some("user") } else { None },
            "entity_category": self.entity_category.map(EntityCategory::as_str),
            "entity_id": self.entity_id,
            "hidden_by": if self.hidden { Some("user") } else { None },
            "icon": self.icon,
            "id": self.id,
            "has_entity_name": false,
            "labels": [],
            "modified_at": self.modified_at.to_iso(),
            "name": self.name,
            "options": {},
            "original_device_class": self.original_device_class,
            "original_icon": self.original_icon,
            "original_name": self.original_name,
            "platform": self.platform,
            "suggested_object_id": null,
            "supported_features": 0,
            "translation_key": null,
            "unique_id": self.unique_id,
            "previous_unique_id": null,
            "unit_of_measurement": null,
        })
    }

    fn from_storage(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let t = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .and_then(Timestamp::parse_iso)
                .unwrap_or_default()
        };
        let set = |k: &str| v.get(k).is_some_and(|x| !x.is_null());
        Some(Self {
            id: s("id").unwrap_or_else(|| random_hex(16)),
            entity_id: EntityId::parse(&s("entity_id")?).ok()?,
            // HA allows numbers here in old files.
            unique_id: match v.get("unique_id")? {
                Value::String(u) => u.clone(),
                other => other.to_string(),
            },
            platform: s("platform")?,
            name: s("name"),
            original_name: s("original_name"),
            icon: s("icon"),
            original_icon: s("original_icon"),
            device_class: s("device_class"),
            original_device_class: s("original_device_class"),
            entity_category: s("entity_category")
                .as_deref()
                .and_then(EntityCategory::parse),
            device_id: s("device_id"),
            area_id: s("area_id"),
            disabled: set("disabled_by"),
            hidden: set("hidden_by"),
            created_at: t("created_at"),
            modified_at: t("modified_at"),
        })
    }
}

/// A user's change to an entity; `None` leaves a field, `Some(None)` resets it to the
/// integration's value.
#[derive(Debug, Clone, Default)]
pub struct EntityPatch {
    pub name: Option<Option<String>>,
    pub icon: Option<Option<String>>,
    pub device_class: Option<Option<String>>,
    pub area_id: Option<Option<String>>,
    pub disabled: Option<bool>,
    pub hidden: Option<bool>,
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
    pub device_id: Option<String>,
}

pub struct EntityRegistry {
    inner: RwLock<Inner>,
    pub(crate) dirty: Dirty,
}

impl Default for EntityRegistry {
    fn default() -> Self {
        Self::new(Arc::new(Notify::new()))
    }
}

#[derive(Default)]
struct Inner {
    entries: BTreeMap<EntityId, EntityEntry>,
    /// `(domain, platform, unique_id)` → entity id.
    by_unique: HashMap<(String, String, String), EntityId>,
}

/// What [`EntityRegistry::get_or_create`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registered {
    Created,
    /// Known already; the integration's values changed (name, icon, device…).
    Updated,
    Unchanged,
}

impl EntityRegistry {
    pub(crate) fn new(wake: Arc<Notify>) -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
            dirty: Dirty::new(wake),
        }
    }

    /// The entity id for `(domain, platform, unique_id)`, creating an entry when new.
    /// A new id is `domain.slug(suggested)`, with `_2`, `_3`… appended while `taken` says it is
    /// in use (by a state without a registry entry, for example). A known entry takes over the
    /// integration's current name, icon, device class and device.
    pub fn get_or_create(
        &self,
        domain: &str,
        new: NewEntry,
        suggested_object_id: &str,
        taken: impl Fn(&str) -> bool,
    ) -> Result<(EntityId, Registered), InvalidEntityId> {
        let key = (
            domain.to_string(),
            new.platform.clone(),
            new.unique_id.clone(),
        );
        let mut inner = self.inner.write();
        if let Some(id) = inner.by_unique.get(&key).cloned() {
            let mut status = Registered::Unchanged;
            if let Some(e) = inner.entries.get_mut(&id) {
                let before = e.clone();
                e.original_name = new.original_name;
                e.original_icon = new.original_icon;
                e.original_device_class = new.device_class;
                e.entity_category = new.entity_category;
                if new.device_id.is_some() {
                    e.device_id = new.device_id;
                }
                if *e != before {
                    e.modified_at = Timestamp::now();
                    status = Registered::Updated;
                }
            }
            drop(inner);
            if status == Registered::Updated {
                self.dirty.mark();
            }
            return Ok((id, status));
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
            device_class: None,
            original_device_class: new.device_class,
            entity_category: new.entity_category,
            device_id: new.device_id,
            area_id: None,
            disabled: false,
            hidden: false,
            created_at: now,
            modified_at: now,
        };
        inner.entries.insert(entity_id.clone(), entry);
        inner.by_unique.insert(key, entity_id.clone());
        drop(inner);
        self.dirty.mark();
        Ok((entity_id, Registered::Created))
    }

    /// Apply a user change. Returns the entry and the previous values of the fields that
    /// changed, as `entity_registry_updated` reports them.
    pub fn update(
        &self,
        entity_id: &str,
        p: EntityPatch,
    ) -> Option<(EntityEntry, Map<String, Value>)> {
        let mut inner = self.inner.write();
        let e = inner.entries.get_mut(entity_id)?;
        let mut changes = Map::new();
        fn set<T: PartialEq + Clone + serde::Serialize>(
            changes: &mut Map<String, Value>,
            key: &str,
            field: &mut T,
            value: Option<T>,
        ) {
            if let Some(v) = value
                && *field != v
            {
                changes.insert(key.into(), json!(field.clone()));
                *field = v;
            }
        }
        let blank = |v: Option<Option<String>>| v.map(|o| o.filter(|s| !s.trim().is_empty()));
        set(&mut changes, "name", &mut e.name, blank(p.name));
        set(&mut changes, "icon", &mut e.icon, blank(p.icon));
        set(
            &mut changes,
            "device_class",
            &mut e.device_class,
            blank(p.device_class),
        );
        set(&mut changes, "area_id", &mut e.area_id, p.area_id);
        if let Some(d) = p.disabled
            && e.disabled != d
        {
            changes.insert("disabled_by".into(), json!(e.disabled.then_some("user")));
            e.disabled = d;
        }
        if let Some(h) = p.hidden
            && e.hidden != h
        {
            changes.insert("hidden_by".into(), json!(e.hidden.then_some("user")));
            e.hidden = h;
        }
        if !changes.is_empty() {
            e.modified_at = Timestamp::now();
        }
        let entry = e.clone();
        drop(inner);
        if !changes.is_empty() {
            self.dirty.mark();
        }
        Some((entry, changes))
    }

    /// Give an entry a new entity id (same domain, not in use; the caller checks). The
    /// integration's unique id now leads to the new id.
    pub fn rename(&self, old: &str, new: &EntityId) -> Option<EntityEntry> {
        let mut inner = self.inner.write();
        if inner.entries.contains_key(new.as_str()) {
            return None;
        }
        let mut e = inner.entries.remove(old)?;
        e.entity_id = new.clone();
        e.modified_at = Timestamp::now();
        inner.by_unique.insert(
            (
                e.domain().to_string(),
                e.platform.clone(),
                e.unique_id.clone(),
            ),
            new.clone(),
        );
        inner.entries.insert(new.clone(), e.clone());
        drop(inner);
        self.dirty.mark();
        Some(e)
    }

    pub fn remove(&self, entity_id: &str) -> Option<EntityEntry> {
        let mut inner = self.inner.write();
        let e = inner.entries.remove(entity_id)?;
        inner.by_unique.remove(&(
            e.domain().to_string(),
            e.platform.clone(),
            e.unique_id.clone(),
        ));
        drop(inner);
        self.dirty.mark();
        Some(e)
    }

    /// Entities in a device, or directly in an area.
    pub fn filter(&self, f: impl Fn(&EntityEntry) -> bool) -> Vec<EntityEntry> {
        self.inner
            .read()
            .entries
            .values()
            .filter(|e| f(e))
            .cloned()
            .collect()
    }

    /// Clear references to a deleted area or device; the entity ids changed.
    pub(crate) fn clear(&self, area_id: Option<&str>, device_id: Option<&str>) -> Vec<EntityId> {
        let mut changed = Vec::new();
        for e in self.inner.write().entries.values_mut() {
            let mut touched = false;
            if area_id.is_some() && e.area_id.as_deref() == area_id {
                e.area_id = None;
                touched = true;
            }
            if device_id.is_some() && e.device_id.as_deref() == device_id {
                e.device_id = None;
                touched = true;
            }
            if touched {
                e.modified_at = Timestamp::now();
                changed.push(e.entity_id.clone());
            }
        }
        if !changed.is_empty() {
            self.dirty.mark();
        }
        changed
    }

    pub(crate) fn load(&self, data: &Value) {
        let mut inner = self.inner.write();
        for v in data
            .get("entities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(e) = EntityEntry::from_storage(v) else {
                tracing::warn!("skipping an unreadable entity registry entry: {v}");
                continue;
            };
            let key = (
                e.domain().to_string(),
                e.platform.clone(),
                e.unique_id.clone(),
            );
            inner.by_unique.insert(key, e.entity_id.clone());
            inner.entries.insert(e.entity_id.clone(), e);
        }
    }

    pub(crate) fn storage(&self) -> (u32, u32, Value) {
        let entities: Vec<Value> = self
            .inner
            .read()
            .entries
            .values()
            .map(EntityEntry::to_storage)
            .collect();
        (
            VERSION.0,
            VERSION.1,
            json!({ "entities": entities, "deleted_entities": [] }),
        )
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
        let (a, status) = reg
            .get_or_create("light", new("a"), "Kitchen", |_| false)
            .unwrap();
        assert_eq!(status, Registered::Created);
        assert_eq!(a.as_str(), "light.kitchen");
        // Same unique id → same entity id.
        let (again, status) = reg
            .get_or_create("light", new("a"), "Other", |_| false)
            .unwrap();
        assert_eq!(again, a);
        assert_eq!(status, Registered::Unchanged);
        // Another unique id with the same name gets a suffix.
        let (b, _) = reg
            .get_or_create("light", new("b"), "Kitchen", |_| false)
            .unwrap();
        assert_eq!(b.as_str(), "light.kitchen_2");
        // Ids taken outside the registry are skipped too.
        let (c, _) = reg
            .get_or_create("light", new("c"), "Kitchen", |id| id == "light.kitchen_3")
            .unwrap();
        assert_eq!(c.as_str(), "light.kitchen_4");
    }

    #[test]
    fn user_changes_and_storage() {
        let reg = EntityRegistry::default();
        reg.get_or_create("light", new("a"), "Kitchen", |_| false)
            .unwrap();
        assert!(reg.dirty.take());
        let (e, changes) = reg
            .update(
                "light.kitchen",
                EntityPatch {
                    name: Some(Some("Ceiling".into())),
                    area_id: Some(Some("kok".into())),
                    hidden: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(e.display_name(), Some("Ceiling"));
        assert_eq!(changes["name"], Value::Null);
        assert_eq!(changes["hidden_by"], Value::Null);
        assert!(reg.dirty.take());
        // An empty name resets to the integration's.
        let (e, _) = reg
            .update(
                "light.kitchen",
                EntityPatch {
                    name: Some(Some(" ".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(e.display_name(), Some("Kitchen"));

        let (_, _, data) = reg.storage();
        let again = EntityRegistry::default();
        again.load(&data);
        assert_eq!(again.list(), reg.list());
        // The loaded entry keeps its id for the same unique id.
        let (id, status) = again
            .get_or_create("light", new("a"), "Whatever", |_| false)
            .unwrap();
        assert_eq!(
            (id.as_str(), status),
            ("light.kitchen", Registered::Unchanged)
        );
        // A new integration name is taken over.
        let mut renamed = new("a");
        renamed.original_name = Some("Kitchen lamp".into());
        let (_, status) = again
            .get_or_create("light", renamed, "Whatever", |_| false)
            .unwrap();
        assert_eq!(status, Registered::Updated);

        assert_eq!(again.clear(Some("kok"), None).len(), 1);
        assert!(again.remove("light.kitchen").is_some());
        let (id, status) = again
            .get_or_create("light", new("a"), "Kitchen", |_| false)
            .unwrap();
        assert_eq!(
            (id.as_str(), status),
            ("light.kitchen", Registered::Created)
        );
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
