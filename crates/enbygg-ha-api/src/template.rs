//! `render_template` for the frontend's markdown cards and the template dev tool.
//!
//! M0 renders once with minijinja and HA's most used state helpers (`states`, `is_state`,
//! `state_attr`). Re-rendering on state changes, and HA's full template API, come with the
//! automation engine in M1.

use enbygg_core::Hass;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::Value;

pub fn render(
    hass: &Hass,
    template: &str,
    variables: &Value,
    strict: bool,
) -> Result<String, String> {
    let mut env = Environment::new();
    if strict {
        env.set_undefined_behavior(UndefinedBehavior::Strict);
    }
    let h = hass.clone();
    env.add_function("states", move |entity_id: String| -> String {
        h.states()
            .get(&entity_id)
            .map(|s| s.state.clone())
            .unwrap_or_else(|| "unknown".to_string())
    });
    let h = hass.clone();
    env.add_function(
        "is_state",
        move |entity_id: String, state: String| -> bool {
            h.states().get(&entity_id).is_some_and(|s| s.state == state)
        },
    );
    let h = hass.clone();
    env.add_function(
        "state_attr",
        move |entity_id: String, attribute: String| -> minijinja::Value {
            h.states()
                .get(&entity_id)
                .and_then(|s| s.attributes.get(&attribute).cloned())
                .map(|v| minijinja::Value::from_serialize(&v))
                .unwrap_or_else(|| minijinja::Value::from(()))
        },
    );
    let ctx = match variables {
        Value::Object(_) => variables.clone(),
        _ => Value::Object(serde_json::Map::new()),
    };
    env.render_str(template, ctx).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use enbygg_core::{Context, CoreConfig, EntityId};
    use serde_json::json;

    #[test]
    fn renders_with_states_and_variables() {
        let hass = Hass::new(CoreConfig::default());
        hass.states()
            .set(
                EntityId::parse("light.kitchen").unwrap(),
                "on",
                json!({"brightness": 128}).as_object().cloned().unwrap(),
                false,
                Context::default(),
            )
            .unwrap();
        let out = render(
            &hass,
            "## Welcome {{ user }} {{ states('light.kitchen') }} {{ is_state('light.kitchen', 'on') }} {{ state_attr('light.kitchen', 'brightness') }}",
            &json!({"user": "Dev"}),
            true,
        )
        .unwrap();
        // Booleans print like Python, as in HA.
        assert_eq!(out, "## Welcome Dev on True 128");
        assert!(render(&hass, "{{ nope }}", &json!({}), true).is_err());
        assert_eq!(render(&hass, "{{ nope }}", &json!({}), false).unwrap(), "");
    }
}
