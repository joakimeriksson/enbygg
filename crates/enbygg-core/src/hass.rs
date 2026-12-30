//! `Hass`: the kernel handle every component and integration holds.

use std::any::{Any, TypeId};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};

use tokio::sync::Notify;

use crate::areas::{Area, AreaError, AreaPatch, AreaRegistry};
use crate::bus::{
    EVENT_AREA_REGISTRY_UPDATED, EVENT_CALL_SERVICE, EVENT_COMPONENT_LOADED,
    EVENT_CORE_CONFIG_UPDATED, EVENT_DEVICE_REGISTRY_UPDATED, EVENT_ENTITY_REGISTRY_UPDATED,
    EVENT_SERVICE_REGISTERED, EventBus,
};
use crate::config::CoreConfig;
use crate::context::Context;
use crate::devices::{Device, DeviceInfo, DevicePatch, DeviceRegistry};
use crate::entity_id::EntityId;
use crate::registry::{EntityEntry, EntityPatch, EntityRegistry};
use crate::service::{
    Handler, Service, ServiceCall, ServiceData, ServiceError, ServiceRegistry, ServiceResult,
    SupportsResponse,
};
use crate::state::StateMachine;
use crate::state::{Attributes, STATE_UNAVAILABLE};
use crate::storage::Store;

/// Cheap to clone; all clones share one kernel.
#[derive(Clone)]
pub struct Hass(Arc<Inner>);

/// Why [`Hass::rename_entity`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameError {
    NotFound,
    /// Not a valid entity id.
    Invalid,
    /// The new id must keep this domain.
    OtherDomain(String),
    /// Another entity has the new id.
    Taken,
}

impl std::fmt::Display for RenameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("Entity not found"),
            Self::Invalid => f.write_str("Invalid entity ID"),
            Self::OtherDomain(d) => write!(f, "The new ID must start with {d}."),
            Self::Taken => f.write_str("Entity with this ID is already registered"),
        }
    }
}

struct Inner {
    bus: EventBus,
    states: StateMachine,
    services: ServiceRegistry,
    entities: EntityRegistry,
    areas: AreaRegistry,
    devices: DeviceRegistry,
    /// Set by [`Hass::enable_storage`]; registries are kept in memory only without it.
    store: Mutex<Option<Store>>,
    save_wake: Arc<Notify>,
    config: RwLock<CoreConfig>,
    components: RwLock<BTreeSet<String>>,
    extensions: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Hass {
    pub fn new(config: CoreConfig) -> Self {
        let bus = EventBus::default();
        let wake = Arc::new(Notify::new());
        Self(Arc::new(Inner {
            states: StateMachine::new(bus.clone()),
            bus,
            services: ServiceRegistry::default(),
            entities: EntityRegistry::new(wake.clone()),
            areas: AreaRegistry::new(wake.clone()),
            devices: DeviceRegistry::new(wake.clone()),
            store: Mutex::new(None),
            save_wake: wake,
            config: RwLock::new(config),
            components: RwLock::new(BTreeSet::new()),
            extensions: Mutex::new(HashMap::new()),
        }))
    }

    pub fn bus(&self) -> &EventBus {
        &self.0.bus
    }

    pub fn states(&self) -> &StateMachine {
        &self.0.states
    }

    pub fn services(&self) -> &ServiceRegistry {
        &self.0.services
    }

    pub fn entities(&self) -> &EntityRegistry {
        &self.0.entities
    }

    pub fn areas(&self) -> &AreaRegistry {
        &self.0.areas
    }

    pub fn devices(&self) -> &DeviceRegistry {
        &self.0.devices
    }

    /// Load the registries from `store` and keep them saved there: changes are written about
    /// a second after they settle, and by [`Hass::flush`]. Call before integrations start.
    /// Entities that are registered but not (yet) provided show as `unavailable`, as in HA, so
    /// dashboards and rules see them from the start.
    pub fn enable_storage(&self, store: Store) {
        if let Some(d) = store.load(crate::registry::STORAGE_KEY) {
            self.0.entities.load(&d);
        }
        if let Some(d) = store.load(crate::areas::STORAGE_KEY) {
            self.0.areas.load(&d);
        }
        if let Some(d) = store.load(crate::devices::STORAGE_KEY) {
            self.0.devices.load(&d);
        }
        *self.0.store.lock() = Some(store);
        for e in self.entities().list() {
            if !e.disabled && self.states().get(e.entity_id.as_str()).is_none() {
                self.write_restored(&e);
            }
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let hass = self.clone();
            rt.spawn(async move {
                loop {
                    hass.0.save_wake.notified().await;
                    // Let a burst of changes (integrations starting) settle.
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    hass.flush();
                }
            });
        }
    }

    /// Write every registry with unsaved changes now.
    pub fn flush(&self) {
        let Some(store) = self.0.store.lock().clone() else {
            return;
        };
        let save = |key: &str, (v, m, data): (u32, u32, Value)| {
            if let Err(e) = store.save_versioned(key, v, m, &data) {
                tracing::error!("cannot save {key}: {e}");
            }
        };
        if self.0.entities.dirty.take() {
            save(crate::registry::STORAGE_KEY, self.0.entities.storage());
        }
        if self.0.areas.dirty.take() {
            save(crate::areas::STORAGE_KEY, self.0.areas.storage());
        }
        if self.0.devices.dirty.take() {
            save(crate::devices::STORAGE_KEY, self.0.devices.storage());
        }
    }

    /// The integration no longer provides the entity, but its registry entry stays (the user
    /// renamed it or gave it a room): its state becomes the same `unavailable` placeholder as
    /// at start, so the user can delete it, and a later entity with the same unique id takes
    /// it over. The integration must already have taken it out of its domain, so it takes no
    /// more commands.
    pub fn release_entity(&self, entity_id: &str) {
        match self.entities().get(entity_id) {
            Some(e) => self.write_restored(&e),
            None => {
                self.states().remove(entity_id, Context::default());
            }
        }
    }

    /// `unavailable` with what the registry knows (`restored: true`), for an entity no
    /// integration provides right now.
    fn write_restored(&self, e: &EntityEntry) {
        let mut a = Attributes::new();
        a.insert("restored".into(), true.into());
        if let Some(n) = e.display_name() {
            a.insert("friendly_name".into(), n.into());
        }
        if let Some(i) = e.effective_icon() {
            a.insert("icon".into(), i.into());
        }
        if let Some(d) = e.effective_device_class() {
            a.insert("device_class".into(), d.into());
        }
        let _ = self.states().set(
            e.entity_id.clone(),
            STATE_UNAVAILABLE,
            a,
            false,
            Context::default(),
        );
    }

    pub(crate) fn fire_registry(&self, event: &str, data: Value) {
        self.bus().fire_json(event, data, Context::default());
    }

    /// Register (or find) a device and return its id; a suggested room becomes an area.
    pub fn register_device(&self, info: &DeviceInfo) -> String {
        let (device, new) = self.0.devices.get_or_create(info, |room| {
            let existed = self.areas().find(room).is_some();
            let area = self.areas().get_or_create(room).ok()?;
            if !existed {
                self.fire_registry(
                    EVENT_AREA_REGISTRY_UPDATED,
                    json!({"action": "create", "area_id": area.area_id}),
                );
            }
            Some(area.area_id)
        });
        if new {
            self.fire_registry(
                EVENT_DEVICE_REGISTRY_UPDATED,
                json!({"action": "create", "device_id": device.id}),
            );
        }
        device.id
    }

    /// A user's change to an entity (`config/entity_registry/update`). The current state is
    /// rewritten at once with the new name and icon; a disabled entity's state is removed.
    /// The bool is true when the change needs a restart to show (enabling an entity).
    pub fn update_entity(
        &self,
        entity_id: &str,
        patch: EntityPatch,
    ) -> Option<(EntityEntry, bool)> {
        let (entry, changes) = self.0.entities.update(entity_id, patch)?;
        if changes.is_empty() {
            return Some((entry, false));
        }
        let enabled = changes.contains_key("disabled_by") && !entry.disabled;
        self.fire_registry(
            EVENT_ENTITY_REGISTRY_UPDATED,
            json!({"action": "update", "entity_id": entity_id, "changes": changes}),
        );
        if entry.disabled {
            self.states().remove(entity_id, Context::default());
        } else if let Some(state) = self.states().get(entity_id) {
            let mut a = state.attributes.as_ref().clone();
            let mut put = |key: &str, v: Option<&str>| match v {
                Some(v) => {
                    a.insert(key.into(), v.into());
                }
                None => {
                    a.remove(key);
                }
            };
            put("friendly_name", entry.display_name());
            put("icon", entry.effective_icon());
            put("device_class", entry.effective_device_class());
            let _ = self.states().set(
                entry.entity_id.clone(),
                &state.state,
                a,
                false,
                state.context.clone(),
            );
        } else if enabled {
            self.write_restored(&entry);
        }
        Some((entry, enabled))
    }

    /// Remove a registry entry the user deleted. Refused while an integration provides the
    /// entity (it would come back at once).
    /// Give an entity a new id, as the user asked. Its handles, its state, its commands and
    /// its history follow; rules and dashboards that name the old id don't.
    pub fn rename_entity(
        &self,
        entity_id: &str,
        new_entity_id: &str,
    ) -> Result<EntityEntry, RenameError> {
        let entry = self
            .entities()
            .get(entity_id)
            .ok_or(RenameError::NotFound)?;
        let new = EntityId::parse(new_entity_id).map_err(|_| RenameError::Invalid)?;
        if new.as_str() == entity_id {
            return Ok(entry);
        }
        if new.domain() != entry.domain() {
            return Err(RenameError::OtherDomain(entry.domain().to_string()));
        }
        let restored =
            |s: &crate::state::State| s.attributes.get("restored") == Some(&Value::Bool(true));
        if self.entities().contains(new.as_str())
            || self
                .states()
                .get(new.as_str())
                .is_some_and(|s| !restored(&s))
        {
            return Err(RenameError::Taken);
        }
        let entry = self
            .0
            .entities
            .rename(entity_id, &new)
            .ok_or(RenameError::Taken)?;
        // Listeners (history, the frontend) learn of the rename before the state moves.
        self.fire_registry(
            EVENT_ENTITY_REGISTRY_UPDATED,
            json!({
                "action": "update",
                "entity_id": new.as_str(),
                "old_entity_id": entity_id,
                "changes": {"entity_id": entity_id},
            }),
        );
        crate::entity::retarget(self, entity_id, &new);
        let old_state = self.states().get(entity_id);
        self.states().remove(entity_id, Context::default());
        // A handle may have written under the new id already; that state is newer.
        let taken = self
            .states()
            .get(new.as_str())
            .is_some_and(|s| !restored(&s));
        if let Some(s) = old_state
            && !taken
        {
            let _ = self.states().set(
                new.clone(),
                &s.state,
                s.attributes.as_ref().clone(),
                false,
                Context::default(),
            );
        }
        tracing::info!("{entity_id} is now {new}");
        Ok(entry)
    }

    pub fn remove_entity(&self, entity_id: &str) -> Result<EntityEntry, &'static str> {
        let entry = self.entities().get(entity_id).ok_or("Entity not found")?;
        if let Some(s) = self.states().get(entity_id)
            && s.attributes.get("restored") != Some(&Value::Bool(true))
        {
            return Err("The entity is still provided by its integration");
        }
        self.0.entities.remove(entity_id);
        self.states().remove(entity_id, Context::default());
        self.fire_registry(
            EVENT_ENTITY_REGISTRY_UPDATED,
            json!({"action": "remove", "entity_id": entity_id}),
        );
        Ok(entry)
    }

    pub fn create_area(&self, name: &str, patch: AreaPatch) -> Result<Area, AreaError> {
        let area = self.areas().create(name, patch)?;
        self.fire_registry(
            EVENT_AREA_REGISTRY_UPDATED,
            json!({"action": "create", "area_id": area.area_id}),
        );
        Ok(area)
    }

    pub fn update_area(&self, area_id: &str, patch: AreaPatch) -> Result<Area, AreaError> {
        let area = self.areas().update(area_id, patch)?;
        self.fire_registry(
            EVENT_AREA_REGISTRY_UPDATED,
            json!({"action": "update", "area_id": area.area_id}),
        );
        Ok(area)
    }

    /// Delete an area; its entities and devices lose it.
    pub fn delete_area(&self, area_id: &str) -> Result<(), AreaError> {
        self.areas().delete(area_id)?;
        for d in self.0.devices.clear_area(area_id) {
            self.fire_registry(
                EVENT_DEVICE_REGISTRY_UPDATED,
                json!({"action": "update", "device_id": d, "changes": {"area_id": area_id}}),
            );
        }
        for e in self.0.entities.clear(Some(area_id), None) {
            self.fire_registry(
                EVENT_ENTITY_REGISTRY_UPDATED,
                json!({"action": "update", "entity_id": e, "changes": {"area_id": area_id}}),
            );
        }
        self.fire_registry(
            EVENT_AREA_REGISTRY_UPDATED,
            json!({"action": "remove", "area_id": area_id}),
        );
        Ok(())
    }

    pub fn update_device(&self, device_id: &str, patch: DevicePatch) -> Option<Device> {
        let (device, changes) = self.0.devices.update(device_id, patch)?;
        if !changes.is_empty() {
            self.fire_registry(
                EVENT_DEVICE_REGISTRY_UPDATED,
                json!({"action": "update", "device_id": device_id, "changes": changes}),
            );
        }
        Some(device)
    }

    /// The area an entity is in: its own, else its device's.
    pub fn area_of(&self, e: &EntityEntry) -> Option<String> {
        e.area_id.clone().or_else(|| {
            e.device_id
                .as_deref()
                .and_then(|d| self.devices().get(d))
                .and_then(|d| d.area_id)
        })
    }

    /// The entity ids an `area_id` / `device_id` target means, HA's `async_extract_referenced_entity_ids`:
    /// hidden and config/diagnostic entities are left out of area and device targets.
    pub fn expand_target(&self, data: &ServiceData) -> Vec<String> {
        let list = |key: &str| -> Vec<String> {
            match data.get(key) {
                Some(Value::String(s)) => s.split(',').map(|p| p.trim().to_string()).collect(),
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            }
        };
        let areas = list("area_id");
        let devices = list("device_id");
        if areas.is_empty() && devices.is_empty() {
            return Vec::new();
        }
        self.entities()
            .filter(|e| {
                if e.hidden || e.disabled || e.entity_category.is_some() {
                    return false;
                }
                let in_device = e.device_id.as_ref().is_some_and(|d| devices.contains(d));
                let in_area = self.area_of(e).is_some_and(|a| areas.contains(&a));
                in_device || in_area
            })
            .into_iter()
            .map(|e| e.entity_id.to_string())
            .collect()
    }

    pub fn config(&self) -> CoreConfig {
        self.0.config.read().clone()
    }

    pub fn set_config(&self, config: CoreConfig) {
        *self.0.config.write() = config;
        self.bus()
            .fire_json(EVENT_CORE_CONFIG_UPDATED, json!({}), Context::default());
    }

    /// Loaded components, HA style: `light`, `demo`, `demo.light`, …
    pub fn components(&self) -> Vec<String> {
        self.0.components.read().iter().cloned().collect()
    }

    pub fn is_loaded(&self, component: &str) -> bool {
        self.0.components.read().contains(component)
    }

    pub fn mark_loaded(&self, component: &str) {
        if self.0.components.write().insert(component.to_string()) {
            self.bus().fire_json(
                EVENT_COMPONENT_LOADED,
                json!({"component": component}),
                Context::default(),
            );
        }
    }

    /// Per-type shared state for optional components, created on first use. This is how a
    /// component keeps its data without the kernel knowing about it.
    pub fn extension<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        let mut map = self.0.extensions.lock();
        let any = map
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()) as Arc<dyn Any + Send + Sync>)
            .clone();
        match any.downcast::<T>() {
            Ok(t) => t,
            // Unreachable: the map is keyed by the type id.
            Err(_) => Arc::new(T::default()),
        }
    }

    pub fn register_service(
        &self,
        domain: &str,
        service: &str,
        description: Value,
        supports_response: SupportsResponse,
        handler: Handler,
    ) {
        let new = self.services().register(
            domain,
            service,
            Service {
                handler,
                description,
                supports_response,
            },
        );
        if new {
            self.bus().fire_json(
                EVENT_SERVICE_REGISTERED,
                json!({"domain": domain, "service": service}),
                Context::default(),
            );
        }
    }

    /// Call a service: fire `call_service`, then run the handler in its own task, so a panic in
    /// an integration becomes an error for this call instead of taking the process down.
    pub async fn call_service(
        &self,
        domain: &str,
        service: &str,
        mut data: ServiceData,
        context: Context,
        return_response: bool,
    ) -> ServiceResult {
        let extra = self.expand_target(&data);
        if !extra.is_empty() {
            let mut ids = crate::service::target_entity_ids(&data);
            for id in extra {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            data.insert("entity_id".into(), json!(ids));
        }
        let svc = self
            .services()
            .get(domain, service)
            .ok_or_else(|| ServiceError::NotFound {
                domain: domain.to_string(),
                service: service.to_string(),
            })?;
        match (svc.supports_response, return_response) {
            (SupportsResponse::None, true) => return Err(ServiceError::ResponseNotSupported),
            (SupportsResponse::Only, false) => return Err(ServiceError::ResponseRequired),
            _ => {}
        }
        self.bus().fire_json(
            EVENT_CALL_SERVICE,
            json!({"domain": domain, "service": service, "service_data": data}),
            context.clone(),
        );
        let call = ServiceCall {
            domain: Arc::from(domain),
            service: Arc::from(service),
            data,
            context,
            return_response,
        };
        match tokio::spawn((svc.handler)(call)).await {
            Ok(result) => result,
            Err(e) => {
                tracing::error!(domain, service, "action handler crashed: {e}");
                Err(ServiceError::Failed(format!(
                    "Action {domain}.{service} failed unexpectedly"
                )))
            }
        }
    }
}

/// Merge a service call's `target` into its data, as HA does: `entity_id`, `device_id`,
/// `area_id`, `floor_id` and `label_id` keys move over.
pub fn merge_target(data: &mut ServiceData, target: &Value) {
    let Some(t) = target.as_object() else {
        return;
    };
    for key in ["entity_id", "device_id", "area_id", "floor_id", "label_id"] {
        if let Some(v) = t.get(key) {
            data.insert(key.to_string(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::handler;

    #[derive(Default)]
    struct Counter(Mutex<u32>);

    #[test]
    fn extensions_are_shared_per_type() {
        let hass = Hass::new(CoreConfig::default());
        *hass.extension::<Counter>().0.lock() += 1;
        assert_eq!(*hass.extension::<Counter>().0.lock(), 1);
    }

    #[tokio::test]
    async fn a_panicking_handler_is_an_error_not_a_crash() {
        let hass = Hass::new(CoreConfig::default());
        hass.register_service(
            "test",
            "boom",
            json!({}),
            SupportsResponse::None,
            handler(|call| async move {
                if !call.service.is_empty() {
                    panic!("integration bug");
                }
                Ok(None)
            }),
        );
        let r = hass
            .call_service(
                "test",
                "boom",
                ServiceData::new(),
                Context::default(),
                false,
            )
            .await;
        assert!(matches!(r, Err(ServiceError::Failed(_))));
        // The kernel keeps working.
        let r = hass
            .call_service(
                "test",
                "nope",
                ServiceData::new(),
                Context::default(),
                false,
            )
            .await;
        assert!(matches!(r, Err(ServiceError::NotFound { .. })));
    }

    #[tokio::test]
    async fn response_rules() {
        let hass = Hass::new(CoreConfig::default());
        hass.register_service(
            "test",
            "plain",
            json!({}),
            SupportsResponse::None,
            handler(|_| async { Ok(None) }),
        );
        let r = hass
            .call_service(
                "test",
                "plain",
                ServiceData::new(),
                Context::default(),
                true,
            )
            .await;
        assert_eq!(r, Err(ServiceError::ResponseNotSupported));
    }

    #[test]
    fn target_merge() {
        let mut data = ServiceData::new();
        merge_target(&mut data, &json!({"entity_id": ["light.a"], "other": 1}));
        assert_eq!(Value::Object(data), json!({"entity_id": ["light.a"]}));
    }
}
