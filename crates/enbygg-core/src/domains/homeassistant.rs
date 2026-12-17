//! `homeassistant.turn_on/turn_off/toggle`: fan a call out to each target's own domain.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::hass::Hass;
use crate::service::{ServiceCall, ServiceResult, SupportsResponse, handler, target_entity_ids};

pub const DOMAIN: &str = "homeassistant";

pub fn setup(hass: &Hass) {
    if hass.is_loaded(DOMAIN) {
        return;
    }
    for service in ["turn_on", "turn_off", "toggle"] {
        let h = hass.clone();
        hass.register_service(
            DOMAIN,
            service,
            json!({"fields": {}, "target": {}}),
            SupportsResponse::None,
            handler(move |call| {
                let h = h.clone();
                async move { fan_out(&h, call).await }
            }),
        );
    }
    hass.mark_loaded(DOMAIN);
}

async fn fan_out(hass: &Hass, call: ServiceCall) -> ServiceResult {
    let ids = target_entity_ids(&call.data);
    let mut by_domain: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if ids.iter().any(|i| i == "all") {
        for id in hass.states().entity_ids(None) {
            by_domain
                .entry(id.domain().to_string())
                .or_default()
                .push(id.to_string());
        }
    } else {
        for id in ids {
            if let Some((domain, _)) = id.split_once('.') {
                by_domain.entry(domain.to_string()).or_default().push(id);
            }
        }
    }
    for (domain, ids) in by_domain {
        // Domains without this service (sensors, …) are skipped, as in HA.
        if domain == DOMAIN || !hass.services().has(&domain, &call.service) {
            continue;
        }
        let mut data = call.data.clone();
        data.insert("entity_id".into(), Value::from(ids));
        hass.call_service(&domain, &call.service, data, call.context.clone(), false)
            .await?;
    }
    Ok(None)
}
