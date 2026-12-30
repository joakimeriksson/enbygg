//! Entities: what an integration describes, the handle it publishes state through, and the
//! per-domain component that routes service calls to entities.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde_json::Value;

use crate::bus::EVENT_ENTITY_REGISTRY_UPDATED;
use crate::context::Context;
use crate::devices::DeviceInfo;
use crate::entity_id::{EntityId, InvalidEntityId};
use crate::hass::Hass;
use crate::registry::{EntityCategory, NewEntry, Registered, free_entity_id};
use crate::service::{ServiceData, target_entity_ids};
use crate::state::{Attributes, STATE_UNAVAILABLE};

/// How long a service call's context sticks to the entity it targeted (HA's
/// `CONTEXT_RECENT_TIME`): the state write that follows is attributed to that call.
const CONTEXT_RECENT: Duration = Duration::from_secs(5);

/// An entity as its integration describes it.
#[derive(Debug, Clone, Default)]
pub struct EntityInfo {
    /// The integration's domain, e.g. `demo` or `mqtt`.
    pub platform: String,
    /// Stable id within the platform. With one, the entity is in the registry and keeps its
    /// `entity_id` (and user overrides) across restarts.
    pub unique_id: Option<String>,
    pub name: Option<String>,
    pub icon: Option<String>,
    pub device_class: Option<String>,
    pub entity_category: Option<EntityCategory>,
    /// The device this entity belongs to; registered in the device registry.
    pub device: Option<DeviceInfo>,
}

impl EntityInfo {
    pub fn new(platform: &str, unique_id: &str) -> Self {
        Self {
            platform: platform.to_string(),
            unique_id: Some(unique_id.to_string()),
            ..Default::default()
        }
    }

    pub fn name(mut self, name: &str) -> Self {
        self.name = Some(name.to_string());
        self
    }

    pub fn icon(mut self, icon: &str) -> Self {
        self.icon = Some(icon.to_string());
        self
    }

    pub fn device_class(mut self, device_class: &str) -> Self {
        self.device_class = Some(device_class.to_string());
        self
    }

    pub fn category(mut self, category: EntityCategory) -> Self {
        self.entity_category = Some(category);
        self
    }

    pub fn device(mut self, device: DeviceInfo) -> Self {
        self.device = Some(device);
        self
    }
}

/// What an integration holds to publish one entity's state. Cheap to clone.
#[derive(Clone)]
pub struct EntityHandle(Arc<HandleInner>);

struct HandleInner {
    hass: Hass,
    /// Changes when the user renames the entity ([`Hass::rename_entity`]).
    entity_id: RwLock<EntityId>,
    info: EntityInfo,
    context: Mutex<Option<(Context, Instant)>>,
}

impl EntityHandle {
    /// Pick (or look up) the entity id for a new entity of `domain`.
    pub fn register(hass: &Hass, domain: &str, info: EntityInfo) -> Result<Self, InvalidEntityId> {
        let suggested = info
            .name
            .clone()
            .or_else(|| info.unique_id.clone())
            .unwrap_or_else(|| info.platform.clone());
        let states = hass.states();
        let entity_id = match &info.unique_id {
            Some(unique_id) => {
                let device_id = info.device.as_ref().map(|d| hass.register_device(d));
                let (id, status) = hass.entities().get_or_create(
                    domain,
                    NewEntry {
                        platform: info.platform.clone(),
                        unique_id: unique_id.clone(),
                        original_name: info.name.clone(),
                        original_icon: info.icon.clone(),
                        device_class: info.device_class.clone(),
                        entity_category: info.entity_category,
                        device_id,
                    },
                    &suggested,
                    // A restored placeholder is ours to take over, not a clash.
                    |id| {
                        states.get(id).is_some_and(|s| {
                            s.attributes.get("restored") != Some(&Value::Bool(true))
                        })
                    },
                )?;
                match status {
                    Registered::Created => hass.fire_registry(
                        EVENT_ENTITY_REGISTRY_UPDATED,
                        serde_json::json!({"action": "create", "entity_id": id}),
                    ),
                    Registered::Updated => hass.fire_registry(
                        EVENT_ENTITY_REGISTRY_UPDATED,
                        serde_json::json!({"action": "update", "entity_id": id, "changes": {}}),
                    ),
                    Registered::Unchanged => {}
                }
                id
            }
            None => free_entity_id(domain, &suggested, |id| {
                states.get(id).is_some() || hass.entities().contains(id)
            })?,
        };
        let handle = Self(Arc::new(HandleInner {
            hass: hass.clone(),
            entity_id: RwLock::new(entity_id.clone()),
            info,
            context: Mutex::new(None),
        }));
        let live = hass.extension::<LiveHandles>();
        let mut live = live.0.lock();
        let list = live.entry(entity_id).or_default();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&handle.0));
        drop(live);
        Ok(handle)
    }

    /// The entity's id now: it follows a rename, so look it up again rather than keep it.
    pub fn entity_id(&self) -> EntityId {
        self.0.entity_id.read().clone()
    }

    pub fn hass(&self) -> &Hass {
        &self.0.hass
    }

    pub fn info(&self) -> &EntityInfo {
        &self.0.info
    }

    /// Attribute the next state write(s) to this context (a service call that targeted us).
    pub fn set_context(&self, context: Context) {
        *self.0.context.lock() = Some((context, Instant::now()));
    }

    fn current_context(&self) -> Context {
        match &*self.0.context.lock() {
            Some((ctx, at)) if at.elapsed() < CONTEXT_RECENT => ctx.clone(),
            _ => Context::default(),
        }
    }

    /// Write the state with domain attributes; the entity's own attributes (`device_class`,
    /// `friendly_name`, `icon`) are appended, and user overrides from the registry win. A
    /// disabled entity writes nothing.
    pub fn write(&self, state: &str, mut attributes: Attributes) {
        let entry = self.hass().entities().get(self.entity_id().as_str());
        if entry.as_ref().is_some_and(|e| e.disabled) {
            return;
        }
        let info = self.info();
        let device_class = entry
            .as_ref()
            .and_then(|e| e.device_class.clone())
            .or_else(|| info.device_class.clone());
        if let Some(dc) = device_class {
            attributes.insert("device_class".into(), Value::String(dc));
        }
        let name = entry
            .as_ref()
            .and_then(|e| e.name.clone())
            .or_else(|| info.name.clone());
        if let Some(n) = name {
            attributes.insert("friendly_name".into(), Value::String(n));
        }
        let icon = entry
            .as_ref()
            .and_then(|e| e.icon.clone())
            .or_else(|| info.icon.clone());
        if let Some(i) = icon {
            attributes.insert("icon".into(), Value::String(i));
        }
        let result = self.hass().states().set(
            self.entity_id().clone(),
            state,
            attributes,
            false,
            self.current_context(),
        );
        if let Err(e) = result {
            tracing::warn!(entity_id = %self.entity_id(), "state not written: {e}");
        }
    }

    pub fn set_unavailable(&self) {
        self.write(STATE_UNAVAILABLE, Attributes::new());
    }

    /// The integration removed the entity for good (e.g. MQTT discovery deleted it): drop its
    /// state and its registry entry. Domains also drop it from their component.
    pub fn remove(&self) {
        let entity_id = self.entity_id();
        let id = entity_id.as_str();
        let hass = self.hass();
        hass.states().remove(id, Context::default());
        if hass.entities().remove(id).is_some() {
            hass.fire_registry(
                crate::bus::EVENT_ENTITY_REGISTRY_UPDATED,
                serde_json::json!({"action": "remove", "entity_id": id}),
            );
        }
    }
}

/// Every handle given out, by entity id, so a rename can move them all.
#[derive(Default)]
struct LiveHandles(Mutex<HashMap<EntityId, Vec<Weak<HandleInner>>>>);

/// What other parts of the server do when an entity is renamed: `(old id, new id)`.
type RenameHook = Arc<dyn Fn(&str, &EntityId) + Send + Sync>;

#[derive(Default)]
pub(crate) struct RenameHooks(Mutex<Vec<RenameHook>>);

/// Point every live handle of `old` at `new`, then tell the hooks.
pub(crate) fn retarget(hass: &Hass, old: &str, new: &EntityId) {
    let live = hass.extension::<LiveHandles>();
    let moved = live.0.lock().remove(old).unwrap_or_default();
    let moved: Vec<_> = moved.into_iter().filter(|w| w.strong_count() > 0).collect();
    for w in &moved {
        if let Some(h) = w.upgrade() {
            *h.entity_id.write() = new.clone();
        }
    }
    if !moved.is_empty() {
        live.0.lock().entry(new.clone()).or_default().extend(moved);
    }
    let hooks: Vec<RenameHook> = hass.extension::<RenameHooks>().0.lock().clone();
    for hook in hooks {
        hook(old, new);
    }
}

impl Hass {
    /// Run `f(old id, new id)` whenever an entity is renamed, for code that keeps entity ids
    /// in its own maps. It runs after the handles moved and before the state moves.
    pub fn on_entity_renamed(&self, f: impl Fn(&str, &EntityId) + Send + Sync + 'static) {
        self.extension::<RenameHooks>().0.lock().push(Arc::new(f));
    }
}

/// The entities of one domain that one kind of trait object controls (`dyn Light`, …).
/// Stored in [`Hass::extension`], so domains need no field in the kernel.
pub struct EntityComponent<T: ?Sized> {
    entities: RwLock<BTreeMap<EntityId, (Arc<T>, EntityHandle)>>,
}

impl<T: ?Sized> Default for EntityComponent<T> {
    fn default() -> Self {
        Self {
            entities: RwLock::new(BTreeMap::new()),
        }
    }
}

impl<T: ?Sized> EntityComponent<T> {
    pub fn insert(&self, handle: EntityHandle, entity: Arc<T>) {
        self.entities
            .write()
            .insert(handle.entity_id(), (entity, handle));
    }

    /// Move an entity to its new id after a rename.
    pub fn rename(&self, old: &str, new: &EntityId) {
        let mut map = self.entities.write();
        if let Some(e) = map.remove(old) {
            map.insert(new.clone(), e);
        }
    }

    pub fn remove(&self, entity_id: &str) -> bool {
        self.entities.write().remove(entity_id).is_some()
    }

    pub fn get(&self, entity_id: &str) -> Option<(Arc<T>, EntityHandle)> {
        self.entities.read().get(entity_id).cloned()
    }

    pub fn len(&self) -> usize {
        self.entities.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The entities a service call targets: `entity_id: all`, or the listed ids that belong to
    /// this component. Unknown ids are skipped, as HA does.
    pub fn resolve(&self, data: &ServiceData) -> Vec<(Arc<T>, EntityHandle)> {
        let ids = target_entity_ids(data);
        let entities = self.entities.read();
        if ids.iter().any(|i| i == "all") {
            return entities.values().cloned().collect();
        }
        ids.iter()
            .filter_map(|id| entities.get(id.as_str()).cloned())
            .collect()
    }
}
