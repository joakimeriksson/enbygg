//! `Hass`: the kernel handle every component and integration holds.

use std::any::{Any, TypeId};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};

use crate::bus::{
    EVENT_CALL_SERVICE, EVENT_COMPONENT_LOADED, EVENT_CORE_CONFIG_UPDATED,
    EVENT_SERVICE_REGISTERED, EventBus,
};
use crate::config::CoreConfig;
use crate::context::Context;
use crate::registry::EntityRegistry;
use crate::service::{
    Handler, Service, ServiceCall, ServiceData, ServiceError, ServiceRegistry, ServiceResult,
    SupportsResponse,
};
use crate::state::StateMachine;

/// Cheap to clone; all clones share one kernel.
#[derive(Clone)]
pub struct Hass(Arc<Inner>);

struct Inner {
    bus: EventBus,
    states: StateMachine,
    services: ServiceRegistry,
    entities: EntityRegistry,
    config: RwLock<CoreConfig>,
    components: RwLock<BTreeSet<String>>,
    extensions: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Hass {
    pub fn new(config: CoreConfig) -> Self {
        let bus = EventBus::default();
        Self(Arc::new(Inner {
            states: StateMachine::new(bus.clone()),
            bus,
            services: ServiceRegistry::default(),
            entities: EntityRegistry::default(),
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
        data: ServiceData,
        context: Context,
        return_response: bool,
    ) -> ServiceResult {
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
