//! `frontend/get_icons`: default icons per entity domain, in the format of HA's `icons.json`.

use serde_json::{Value, json};

/// The `entity_component` icons of one domain, as HA ships them (the subset enbygg uses).
fn domain_icons(domain: &str) -> Option<Value> {
    Some(match domain {
        "light" => {
            json!({"_": {"default": "mdi:lightbulb", "state": {"off": "mdi:lightbulb-off"}}})
        }
        "switch" => json!({
            "_": {"default": "mdi:toggle-switch-variant", "state": {"off": "mdi:toggle-switch-variant-off"}},
            "outlet": {"default": "mdi:power-plug", "state": {"off": "mdi:power-plug-off"}},
            "switch": {"default": "mdi:toggle-switch-variant", "state": {"off": "mdi:toggle-switch-variant-off"}},
        }),
        "sensor" => json!({
            "_": {"default": "mdi:eye"},
            "battery": {"default": "mdi:battery"},
            "carbon_dioxide": {"default": "mdi:molecule-co2"},
            "energy": {"default": "mdi:lightning-bolt"},
            "humidity": {"default": "mdi:water-percent"},
            "illuminance": {"default": "mdi:brightness-5"},
            "power": {"default": "mdi:flash"},
            "pressure": {"default": "mdi:gauge"},
            "temperature": {"default": "mdi:thermometer"},
            "timestamp": {"default": "mdi:clock"},
        }),
        "binary_sensor" => json!({
            "_": {"default": "mdi:radiobox-blank", "state": {"on": "mdi:checkbox-marked-circle"}},
            "door": {"default": "mdi:door-closed", "state": {"on": "mdi:door-open"}},
            "garage_door": {"default": "mdi:garage", "state": {"on": "mdi:garage-open"}},
            "moisture": {"default": "mdi:water-off", "state": {"on": "mdi:water"}},
            "motion": {"default": "mdi:motion-sensor-off", "state": {"on": "mdi:motion-sensor"}},
            "occupancy": {"default": "mdi:home-outline", "state": {"on": "mdi:home"}},
            "opening": {"default": "mdi:square", "state": {"on": "mdi:square-outline"}},
            "presence": {"default": "mdi:home-outline", "state": {"on": "mdi:home"}},
            "smoke": {"default": "mdi:smoke-detector-variant", "state": {"on": "mdi:smoke-detector-variant-alert"}},
            "window": {"default": "mdi:window-closed", "state": {"on": "mdi:window-open"}},
        }),
        "automation" => json!({
            "_": {"default": "mdi:robot", "state": {"off": "mdi:robot-off", "unavailable": "mdi:robot-confused"}}
        }),
        "notify" => json!({"_": {"default": "mdi:message"}}),
        _ => return None,
    })
}

/// The `get_icons` result for `category` (and optionally one `integration`), given the
/// loaded components.
pub fn get_icons<'a>(
    category: &str,
    integration: Option<&str>,
    components: impl Iterator<Item = &'a str>,
) -> Value {
    let mut resources = serde_json::Map::new();
    if category == "entity_component" {
        for domain in components {
            if integration.is_some_and(|i| i != domain) {
                continue;
            }
            if let Some(icons) = domain_icons(domain) {
                resources.insert(domain.to_string(), icons);
            }
        }
    }
    json!({ "resources": resources })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_component_icons_for_loaded_domains() {
        let r = get_icons("entity_component", None, ["light", "demo"].into_iter());
        assert_eq!(r["resources"]["light"]["_"]["default"], "mdi:lightbulb");
        assert!(r["resources"].get("demo").is_none());
        let other = get_icons("services", None, ["light"].into_iter());
        assert_eq!(other["resources"], json!({}));
    }
}
