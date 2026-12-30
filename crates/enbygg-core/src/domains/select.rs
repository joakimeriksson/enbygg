//! `select`: an entity with one of a fixed list of options (a fan level, a mode).

use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::entity::{EntityComponent, EntityHandle, EntityInfo};
use crate::entity_id::InvalidEntityId;
use crate::hass::Hass;
use crate::service::{ServiceCall, ServiceError, ServiceResult, SupportsResponse, handler};
use crate::state::{Attributes, STATE_UNKNOWN};

pub const DOMAIN: &str = "select";

#[async_trait]
pub trait Select: Send + Sync + 'static {
    /// Pick `option`, one of the entity's options (already checked).
    async fn select_option(&self, option: &str) -> Result<(), ServiceError>;
}

type Component = EntityComponent<dyn Select>;

#[derive(Clone)]
pub struct SelectHandle {
    entity: EntityHandle,
    options: Arc<Mutex<Vec<String>>>,
}

impl SelectHandle {
    pub fn entity(&self) -> &EntityHandle {
        &self.entity
    }

    pub fn options(&self) -> Vec<String> {
        self.options.lock().clone()
    }

    /// The current option; `None` is HA's `unknown`.
    pub fn update(&self, option: Option<&str>) {
        let mut attributes = Attributes::new();
        attributes.insert("options".into(), json!(*self.options.lock()));
        self.entity
            .write(option.unwrap_or(STATE_UNKNOWN), attributes);
    }
}

pub fn add<S: Select>(
    hass: &Hass,
    info: EntityInfo,
    options: Vec<String>,
    make: impl FnOnce(SelectHandle) -> Arc<S>,
) -> Result<Arc<S>, InvalidEntityId> {
    setup(hass);
    let entity = EntityHandle::register(hass, DOMAIN, info)?;
    let handle = SelectHandle {
        entity: entity.clone(),
        options: Arc::new(Mutex::new(options)),
    };
    let select = make(handle.clone());
    hass.extension::<Component>()
        .insert(entity, select.clone() as Arc<dyn Select>);
    hass.extension::<Options>().0.lock().insert(
        handle.entity.entity_id().to_string(),
        handle.options.clone(),
    );
    Ok(select)
}

/// Each select's options, for checking calls before they reach the entity.
#[derive(Default)]
struct Options(Mutex<std::collections::HashMap<String, Arc<Mutex<Vec<String>>>>>);

/// Forget an entity added with [`add`].
pub fn remove(hass: &Hass, entity_id: &str) -> bool {
    hass.extension::<Options>().0.lock().remove(entity_id);
    hass.extension::<Component>().remove(entity_id)
}

pub fn setup(hass: &Hass) {
    if hass.is_loaded(DOMAIN) {
        return;
    }
    let target = json!({"entity": [{"domain": ["select"]}]});
    let services = [
        (
            "select_option",
            json!({"fields": {"option": {"required": true, "selector": {"text": {}}}}, "target": target}),
        ),
        (
            "select_next",
            json!({"fields": {"cycle": {"selector": {"boolean": {}}}}, "target": target}),
        ),
        (
            "select_previous",
            json!({"fields": {"cycle": {"selector": {"boolean": {}}}}, "target": target}),
        ),
        ("select_first", json!({"fields": {}, "target": target})),
        ("select_last", json!({"fields": {}, "target": target})),
    ];
    for (service, schema) in services {
        let h = hass.clone();
        hass.register_service(
            DOMAIN,
            service,
            schema,
            SupportsResponse::None,
            handler(move |call| {
                let h = h.clone();
                async move { handle_call(&h, call).await }
            }),
        );
    }
    let h = hass.clone();
    hass.on_entity_renamed(move |old, new| {
        h.extension::<Component>().rename(old, new);
        let options = h.extension::<Options>();
        let mut o = options.0.lock();
        if let Some(v) = o.remove(old) {
            o.insert(new.to_string(), v);
        }
    });
    hass.mark_loaded(DOMAIN);
}

/// Which option a call asks for, given the options and the current state.
fn choose(
    call: &ServiceCall,
    options: &[String],
    current: Option<&str>,
) -> Result<String, ServiceError> {
    if options.is_empty() {
        return Err(ServiceError::Invalid("this select has no options".into()));
    }
    let at = current.and_then(|c| options.iter().position(|o| o == c));
    let cycle = call
        .data
        .get("cycle")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let last = options.len() - 1;
    let i = match &*call.service {
        "select_option" => {
            let want = call
                .data
                .get("option")
                .and_then(Value::as_str)
                .ok_or_else(|| ServiceError::Invalid("select_option needs an option".into()))?;
            return options
                .iter()
                .find(|o| o.as_str() == want || o.eq_ignore_ascii_case(want))
                .cloned()
                .ok_or_else(|| {
                    ServiceError::Invalid(format!(
                        "`{want}` is not one of the options: {}",
                        options.join(", ")
                    ))
                });
        }
        "select_first" => 0,
        "select_last" => last,
        "select_next" => match at {
            Some(i) if i < last => i + 1,
            Some(_) if cycle => 0,
            Some(i) => i,
            None => 0,
        },
        _ => match at {
            Some(0) if cycle => last,
            Some(0) => 0,
            Some(i) => i - 1,
            None => last,
        },
    };
    Ok(options[i].clone())
}

async fn handle_call(hass: &Hass, call: ServiceCall) -> ServiceResult {
    for (select, handle) in hass.extension::<Component>().resolve(&call.data) {
        let id = handle.entity_id().to_string();
        let options = hass
            .extension::<Options>()
            .0
            .lock()
            .get(&id)
            .map(|o| o.lock().clone())
            .unwrap_or_default();
        let current = hass.states().get(&id).map(|s| s.state.to_string());
        let option = choose(&call, &options, current.as_deref())?;
        handle.set_context(call.context.clone());
        select.select_option(&option).await?;
    }
    Ok(None::<Value>)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Context;

    fn call(service: &str, data: Value) -> ServiceCall {
        ServiceCall {
            domain: DOMAIN.into(),
            service: service.into(),
            data: data.as_object().cloned().unwrap_or_default(),
            context: Context::default(),
            return_response: false,
        }
    }

    #[test]
    fn options_are_chosen_like_ha() {
        let o: Vec<String> = ["Off", "Low", "Normal", "High"].map(String::from).into();
        let pick = |s, d, c| choose(&call(s, d), &o, c);
        assert_eq!(
            pick("select_option", json!({"option": "high"}), None).unwrap(),
            "High"
        );
        assert!(matches!(
            pick("select_option", json!({"option": "Turbo"}), None),
            Err(ServiceError::Invalid(m)) if m.contains("Off, Low, Normal, High")
        ));
        assert_eq!(
            pick("select_next", json!({}), Some("Low")).unwrap(),
            "Normal"
        );
        assert_eq!(pick("select_next", json!({}), Some("High")).unwrap(), "Off");
        assert_eq!(
            pick("select_next", json!({"cycle": false}), Some("High")).unwrap(),
            "High"
        );
        assert_eq!(
            pick("select_previous", json!({}), Some("Off")).unwrap(),
            "High"
        );
        assert_eq!(
            pick("select_first", json!({}), Some("High")).unwrap(),
            "Off"
        );
        assert_eq!(pick("select_last", json!({}), None).unwrap(), "High");
    }
}
