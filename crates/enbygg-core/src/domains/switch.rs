//! `switch`: on/off entities and their services.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::entity::{EntityComponent, EntityHandle, EntityInfo};
use crate::entity_id::InvalidEntityId;
use crate::hass::Hass;
use crate::service::{ServiceCall, ServiceError, ServiceResult, SupportsResponse, handler};
use crate::state::{Attributes, STATE_OFF, STATE_ON, STATE_UNKNOWN};

pub const DOMAIN: &str = "switch";

#[async_trait]
pub trait Switch: Send + Sync + 'static {
    async fn turn_on(&self) -> Result<(), ServiceError>;
    async fn turn_off(&self) -> Result<(), ServiceError>;
}

type Component = EntityComponent<dyn Switch>;

#[derive(Clone)]
pub struct SwitchHandle {
    entity: EntityHandle,
}

impl SwitchHandle {
    pub fn entity(&self) -> &EntityHandle {
        &self.entity
    }

    /// `None` is HA's `unknown`.
    pub fn update(&self, is_on: Option<bool>) {
        let state = match is_on {
            Some(true) => STATE_ON,
            Some(false) => STATE_OFF,
            None => STATE_UNKNOWN,
        };
        self.entity.write(state, Attributes::new());
    }
}

pub fn add<S: Switch>(
    hass: &Hass,
    info: EntityInfo,
    make: impl FnOnce(SwitchHandle) -> Arc<S>,
) -> Result<Arc<S>, InvalidEntityId> {
    setup(hass);
    let entity = EntityHandle::register(hass, DOMAIN, info)?;
    let switch = make(SwitchHandle {
        entity: entity.clone(),
    });
    hass.extension::<Component>()
        .insert(entity, switch.clone() as Arc<dyn Switch>);
    Ok(switch)
}

/// Forget an entity added with [`add`] (its state and registry entry go with
/// [`EntityHandle::remove`]).
pub fn remove(hass: &Hass, entity_id: &str) -> bool {
    hass.extension::<Component>().remove(entity_id)
}

pub fn setup(hass: &Hass) {
    if hass.is_loaded(DOMAIN) {
        return;
    }
    for service in ["turn_on", "turn_off", "toggle"] {
        let h = hass.clone();
        hass.register_service(
            DOMAIN,
            service,
            json!({"fields": {}, "target": {"entity": [{"domain": ["switch"]}]}}),
            SupportsResponse::None,
            handler(move |call| {
                let h = h.clone();
                async move { handle_call(&h, call).await }
            }),
        );
    }
    let h = hass.clone();
    hass.on_entity_renamed(move |old, new| h.extension::<Component>().rename(old, new));
    hass.mark_loaded(DOMAIN);
}

async fn handle_call(hass: &Hass, call: ServiceCall) -> ServiceResult {
    for (switch, handle) in hass.extension::<Component>().resolve(&call.data) {
        let on = match &*call.service {
            "turn_on" => true,
            "turn_off" => false,
            _ => !hass
                .states()
                .get(handle.entity_id().as_str())
                .is_some_and(|s| s.is_on()),
        };
        handle.set_context(call.context.clone());
        if on {
            switch.turn_on().await?;
        } else {
            switch.turn_off().await?;
        }
    }
    Ok(None::<Value>)
}
