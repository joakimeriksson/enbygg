//! Service registry: `domain → service → async handler`, registered at runtime.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::RwLock;
use serde_json::{Map, Value};

use crate::context::Context;

pub type ServiceData = Map<String, Value>;
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
pub type ServiceResult = Result<Option<Value>, ServiceError>;
pub type Handler = Arc<dyn Fn(ServiceCall) -> BoxFuture<ServiceResult> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct ServiceCall {
    pub domain: Arc<str>,
    pub service: Arc<str>,
    /// Service data with `target` merged in, as HA does.
    pub data: ServiceData,
    pub context: Context,
    pub return_response: bool,
}

/// Whether a service returns response data: HA's `SupportsResponse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SupportsResponse {
    #[default]
    None,
    Optional,
    Only,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    NotFound {
        domain: String,
        service: String,
    },
    /// The data failed validation (HA's `vol.Invalid`).
    Invalid(String),
    /// The handler ran and failed (HA's `HomeAssistantError`).
    Failed(String),
    ResponseNotSupported,
    ResponseRequired,
}

impl ServiceError {
    /// The WebSocket error code HA uses for this error.
    pub fn ws_code(&self) -> &'static str {
        match self {
            ServiceError::NotFound { .. } => "not_found",
            ServiceError::Invalid(_) => "invalid_format",
            ServiceError::Failed(_) => "home_assistant_error",
            ServiceError::ResponseNotSupported | ServiceError::ResponseRequired => {
                "service_validation_error"
            }
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServiceError::NotFound { domain, service } => {
                write!(f, "Service {domain}.{service} not found.")
            }
            ServiceError::Invalid(m) | ServiceError::Failed(m) => f.write_str(m),
            ServiceError::ResponseNotSupported => f.write_str(
                "An action which does not return responses can't be called with return_response=True",
            ),
            ServiceError::ResponseRequired => f.write_str(
                "The action requires responses and must be called with return_response=True",
            ),
        }
    }
}

impl std::error::Error for ServiceError {}

pub struct Service {
    pub handler: Handler,
    /// `{"fields": {...}, "target": {...}}` as `get_services` returns it.
    pub description: Value,
    pub supports_response: SupportsResponse,
}

#[derive(Default)]
pub struct ServiceRegistry {
    services: RwLock<BTreeMap<String, BTreeMap<String, Arc<Service>>>>,
}

impl ServiceRegistry {
    /// Register (or replace) a service. Returns `true` when it is new.
    pub fn register(&self, domain: &str, service: &str, svc: Service) -> bool {
        self.services
            .write()
            .entry(domain.to_string())
            .or_default()
            .insert(service.to_string(), Arc::new(svc))
            .is_none()
    }

    pub fn remove(&self, domain: &str, service: &str) -> bool {
        let mut all = self.services.write();
        let Some(d) = all.get_mut(domain) else {
            return false;
        };
        let removed = d.remove(service).is_some();
        if d.is_empty() {
            all.remove(domain);
        }
        removed
    }

    pub fn get(&self, domain: &str, service: &str) -> Option<Arc<Service>> {
        self.services.read().get(domain)?.get(service).cloned()
    }

    pub fn has(&self, domain: &str, service: &str) -> bool {
        self.get(domain, service).is_some()
    }

    /// `get_services`: `{domain: {service: description}}`.
    pub fn describe(&self) -> Value {
        let all = self.services.read();
        let mut out = Map::new();
        for (domain, services) in all.iter() {
            let d: Map<String, Value> = services
                .iter()
                .map(|(name, s)| (name.clone(), s.description.clone()))
                .collect();
            out.insert(domain.clone(), Value::Object(d));
        }
        Value::Object(out)
    }
}

/// Build a [`Handler`] from an async closure.
pub fn handler<F, Fut>(f: F) -> Handler
where
    F: Fn(ServiceCall) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ServiceResult> + Send + 'static,
{
    Arc::new(move |call| Box::pin(f(call)))
}

/// Entity ids named by `entity_id` in service data: a string (comma-separated allowed), a list,
/// or `"all"`. `device_id`, `area_id` and `label_id` targets are resolved by the caller (M1).
pub fn target_entity_ids(data: &ServiceData) -> Vec<String> {
    match data.get("entity_id") {
        Some(Value::String(s)) => s
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registers_and_describes() {
        let reg = ServiceRegistry::default();
        let svc = || Service {
            handler: handler(|_| async { Ok(None) }),
            description: json!({"fields": {}}),
            supports_response: SupportsResponse::None,
        };
        assert!(reg.register("light", "turn_on", svc()));
        assert!(!reg.register("light", "turn_on", svc()));
        assert!(reg.has("light", "turn_on"));
        assert_eq!(
            reg.describe(),
            json!({"light": {"turn_on": {"fields": {}}}})
        );
        assert!(reg.remove("light", "turn_on"));
        assert_eq!(reg.describe(), json!({}));
    }

    #[test]
    fn targets() {
        let d = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(
            target_entity_ids(&d(json!({"entity_id": "light.a, light.b"}))),
            ["light.a", "light.b"]
        );
        assert_eq!(
            target_entity_ids(&d(json!({"entity_id": ["light.a"]}))),
            ["light.a"]
        );
        assert!(target_entity_ids(&d(json!({}))).is_empty());
    }
}
