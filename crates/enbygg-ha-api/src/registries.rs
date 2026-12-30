//! The entity, device and area registry commands of the Settings pages
//! (`config/entity_registry/*`, `config/device_registry/*`, `config/area_registry/*`).

use enbygg_core::Hass;
use enbygg_core::areas::{AreaError, AreaPatch};
use enbygg_core::devices::DevicePatch;
use enbygg_core::registry::EntityPatch;
use serde_json::{Map, Value, json};

type Reply = Result<Value, (&'static str, String)>;

fn invalid(m: impl Into<String>) -> (&'static str, String) {
    ("invalid_format", m.into())
}

/// A field that may be absent (leave as is), `null` (clear) or a string.
fn opt_str(
    msg: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<String>>, (&'static str, String)> {
    match msg.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(invalid(format!(
            "expected str for dictionary value @ data['{key}']"
        ))),
    }
}

fn str_list(
    msg: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, (&'static str, String)> {
    match msg.get(key) {
        None => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid(format!("expected str in data['{key}']")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(invalid(format!("expected a list for data['{key}']"))),
    }
}

/// `disabled_by` / `hidden_by`: `null` or `"user"` (an integration's reasons are not the
/// user's to set).
fn by_user(msg: &Map<String, Value>, key: &str) -> Result<Option<bool>, (&'static str, String)> {
    match msg.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(false)),
        Some(Value::String(s)) if s == "user" => Ok(Some(true)),
        Some(_) => Err(invalid(format!(
            "value must be one of ['user'] for dictionary value @ data['{key}']"
        ))),
    }
}

fn required<'a>(msg: &'a Map<String, Value>, key: &str) -> Result<&'a str, (&'static str, String)> {
    msg.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("required key not provided @ data['{key}']")))
}

fn area_patch(msg: &Map<String, Value>) -> Result<AreaPatch, (&'static str, String)> {
    Ok(AreaPatch {
        name: opt_str(msg, "name")?.flatten(),
        icon: opt_str(msg, "icon")?,
        picture: opt_str(msg, "picture")?,
        floor_id: opt_str(msg, "floor_id")?,
        aliases: str_list(msg, "aliases")?,
        labels: str_list(msg, "labels")?,
        humidity_entity_id: opt_str(msg, "humidity_entity_id")?,
        temperature_entity_id: opt_str(msg, "temperature_entity_id")?,
    })
}

fn area_error(e: AreaError) -> (&'static str, String) {
    match e {
        AreaError::NotFound => ("not_found", e.to_string()),
        _ => ("invalid_info", e.to_string()),
    }
}

/// Answer a registry command, or `None` when `kind` is not one.
pub fn command(hass: &Hass, kind: &str, msg: &Map<String, Value>, is_admin: bool) -> Option<Reply> {
    let admin = |f: &dyn Fn() -> Reply| -> Reply {
        if is_admin {
            f()
        } else {
            Err(("unauthorized", "Unauthorized".into()))
        }
    };
    let reply = match kind {
        "config/entity_registry/list_for_display" => Ok(hass.entities().list_for_display()),
        "config/entity_registry/list" => Ok(Value::Array(
            hass.entities().list().iter().map(|e| e.to_json()).collect(),
        )),
        "config/entity_registry/get" => required(msg, "entity_id").and_then(|id| {
            hass.entities()
                .get(id)
                .map(|e| e.to_extended_json())
                .ok_or(("not_found", "Entity not found".into()))
        }),
        "config/entity_registry/get_entries" => {
            let ids: Vec<String> = match msg.get("entity_ids") {
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                Some(Value::String(s)) => s.split(',').map(|p| p.trim().to_string()).collect(),
                _ => {
                    return Some(Err(invalid(
                        "required key not provided @ data['entity_ids']",
                    )));
                }
            };
            let mut out = Map::new();
            for id in ids {
                let e = hass.entities().get(&id).map(|e| e.to_extended_json());
                out.insert(id, e.unwrap_or(Value::Null));
            }
            Ok(Value::Object(out))
        }
        "config/entity_registry/update" => admin(&|| {
            let mut entity_id = required(msg, "entity_id")?.to_string();
            if hass.entities().get(&entity_id).is_none() {
                return Err(("not_found", "Entity not found".into()));
            }
            if let Some(Some(area)) = opt_str(msg, "area_id")?
                && hass.areas().get(&area).is_none()
            {
                return Err(("invalid_info", format!("Area {area} doesn't exist")));
            }
            let patch = EntityPatch {
                name: opt_str(msg, "name")?,
                icon: opt_str(msg, "icon")?,
                device_class: opt_str(msg, "device_class")?,
                area_id: opt_str(msg, "area_id")?,
                disabled: by_user(msg, "disabled_by")?,
                hidden: by_user(msg, "hidden_by")?,
            };
            if let Some(new) = opt_str(msg, "new_entity_id")?.flatten()
                && new != entity_id
            {
                hass.rename_entity(&entity_id, &new).map_err(|e| match e {
                    enbygg_core::RenameError::NotFound => ("not_found", e.to_string()),
                    _ => ("invalid_info", e.to_string()),
                })?;
                entity_id = new;
            }
            let (entry, restart) = hass
                .update_entity(&entity_id, patch)
                .ok_or(("not_found", "Entity not found".into()))?;
            let mut r = json!({ "entity_entry": entry.to_extended_json() });
            if restart {
                r["require_restart"] = true.into();
            }
            Ok(r)
        }),
        "config/entity_registry/remove" => admin(&|| {
            let entity_id = required(msg, "entity_id")?;
            match hass.remove_entity(entity_id) {
                Ok(_) => Ok(Value::Null),
                Err(m) if m == "Entity not found" => Err(("not_found", m.into())),
                Err(m) => Err(("home_assistant_error", m.into())),
            }
        }),

        "config/device_registry/list" => Ok(Value::Array(
            hass.devices().list().iter().map(|d| d.to_json()).collect(),
        )),
        "config/device_registry/update" => admin(&|| {
            let device_id = required(msg, "device_id")?;
            if let Some(Some(area)) = opt_str(msg, "area_id")?
                && hass.areas().get(&area).is_none()
            {
                return Err(("invalid_info", format!("Area {area} doesn't exist")));
            }
            let patch = DevicePatch {
                name_by_user: opt_str(msg, "name_by_user")?,
                area_id: opt_str(msg, "area_id")?,
                disabled: by_user(msg, "disabled_by")?,
                labels: str_list(msg, "labels")?,
            };
            hass.update_device(device_id, patch)
                .map(|d| d.to_json())
                .ok_or(("not_found", "Device not found".into()))
        }),

        "config/area_registry/list" => Ok(Value::Array(
            hass.areas().list().iter().map(|a| a.to_json()).collect(),
        )),
        "config/area_registry/create" => admin(&|| {
            let name = required(msg, "name")?;
            let mut patch = area_patch(msg)?;
            patch.name = None;
            hass.create_area(name, patch)
                .map(|a| a.to_json())
                .map_err(area_error)
        }),
        "config/area_registry/update" => admin(&|| {
            let area_id = required(msg, "area_id")?;
            hass.update_area(area_id, area_patch(msg)?)
                .map(|a| a.to_json())
                .map_err(area_error)
        }),
        "config/area_registry/delete" => admin(&|| {
            let area_id = required(msg, "area_id")?;
            hass.delete_area(area_id)
                .map(|()| json!("success"))
                .map_err(area_error)
        }),
        // Which integration provides each entity (the entity settings dialog shows it).
        "entity/source" => {
            let mut out = Map::new();
            for e in hass.entities().list() {
                out.insert(e.entity_id.to_string(), json!({ "domain": e.platform }));
            }
            Ok(Value::Object(out))
        }
        "search/related" => {
            let item = required(msg, "item_id");
            let kind = required(msg, "item_type");
            match (kind, item) {
                (Ok(kind), Ok(item)) => Ok(related(hass, kind, item)),
                (Err(e), _) | (_, Err(e)) => Err(e),
            }
        }
        _ => return None,
    };
    Some(reply)
}

/// `search/related` for areas, devices and entities: what the item contains or belongs to.
fn related(hass: &Hass, kind: &str, item: &str) -> Value {
    let mut areas: Vec<String> = Vec::new();
    let mut devices: Vec<String> = Vec::new();
    let mut entities: Vec<String> = Vec::new();
    let add = |list: &mut Vec<String>, v: String| {
        if !list.contains(&v) {
            list.push(v);
        }
    };
    match kind {
        "area" => {
            for d in hass.devices().list() {
                if d.area_id.as_deref() == Some(item) {
                    add(&mut devices, d.id);
                }
            }
            for e in hass.entities().list() {
                if hass.area_of(&e).as_deref() == Some(item) {
                    add(&mut entities, e.entity_id.to_string());
                }
            }
        }
        "device" => {
            if let Some(a) = hass.devices().get(item).and_then(|d| d.area_id) {
                add(&mut areas, a);
            }
            for e in hass.entities().list() {
                if e.device_id.as_deref() == Some(item) {
                    add(&mut entities, e.entity_id.to_string());
                }
            }
        }
        "entity" => {
            if let Some(e) = hass.entities().get(item) {
                if let Some(a) = hass.area_of(&e) {
                    add(&mut areas, a);
                }
                if let Some(d) = e.device_id {
                    add(&mut devices, d);
                }
            }
        }
        _ => {}
    }
    let mut out = Map::new();
    for (k, v) in [("area", areas), ("device", devices), ("entity", entities)] {
        if !v.is_empty() {
            out.insert(k.into(), json!(v));
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use enbygg_core::{CoreConfig, DeviceInfo, EntityHandle, EntityInfo};

    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn areas_devices_and_entities() {
        let hass = Hass::new(CoreConfig::default());
        let run = |kind: &str, msg: Value| command(&hass, kind, &obj(msg), true).unwrap();

        let area = run("config/area_registry/create", json!({"name": "Kök"})).unwrap();
        assert_eq!(area["area_id"], "kok");
        assert_eq!(
            run("config/area_registry/create", json!({"name": "kök"}))
                .unwrap_err()
                .0,
            "invalid_info"
        );

        let info = EntityInfo::new("test", "bulb").name("Bulb").device(
            DeviceInfo::new("test", "dev1")
                .name("Bulb device")
                .suggested_area("Hall"),
        );
        let handle = EntityHandle::register(&hass, "light", info).unwrap();
        handle.write("on", Default::default());
        // The suggested room became an area, and the device is in it.
        let devices = run("config/device_registry/list", json!({})).unwrap();
        assert_eq!(devices[0]["area_id"], "hall");
        let device_id = devices[0]["id"].as_str().unwrap().to_string();

        let r = run(
            "config/entity_registry/update",
            json!({"entity_id": "light.bulb", "name": "Ceiling", "area_id": "kok"}),
        )
        .unwrap();
        assert_eq!(r["entity_entry"]["name"], "Ceiling");
        // The state shows the new name at once.
        assert_eq!(
            hass.states().get("light.bulb").unwrap().attributes["friendly_name"],
            "Ceiling"
        );
        assert_eq!(
            run(
                "config/entity_registry/update",
                json!({"entity_id": "light.bulb", "area_id": "nowhere"})
            )
            .unwrap_err()
            .0,
            "invalid_info"
        );

        // Area targets reach the entity; deleting the area clears it.
        let data = obj(json!({"area_id": "kok"}));
        assert_eq!(hass.expand_target(&data), vec!["light.bulb".to_string()]);
        run("config/area_registry/delete", json!({"area_id": "kok"})).unwrap();
        assert!(hass.entities().get("light.bulb").unwrap().area_id.is_none());
        // Still in the hall through its device.
        assert_eq!(
            hass.expand_target(&obj(json!({"area_id": "hall"}))),
            vec!["light.bulb".to_string()]
        );
        assert_eq!(
            hass.expand_target(&obj(json!({"device_id": device_id}))),
            vec!["light.bulb".to_string()]
        );

        // A provided entity can't be removed; non-admins can't change anything.
        assert_eq!(
            run(
                "config/entity_registry/remove",
                json!({"entity_id": "light.bulb"})
            )
            .unwrap_err()
            .0,
            "home_assistant_error"
        );
        let denied = command(
            &hass,
            "config/area_registry/create",
            &obj(json!({"name": "x"})),
            false,
        );
        assert_eq!(denied.unwrap().unwrap_err().0, "unauthorized");
    }

    #[tokio::test]
    async fn an_entity_can_be_renamed_with_other_changes_in_one_go() {
        let hass = Hass::new(CoreConfig::default());
        let run = |kind: &str, msg: Value| command(&hass, kind, &obj(msg), true).unwrap();
        let h = EntityHandle::register(&hass, "sensor", EntityInfo::new("test", "t").name("T"))
            .unwrap();
        h.write("4", Default::default());
        EntityHandle::register(&hass, "sensor", EntityInfo::new("test", "u").name("U")).unwrap();

        let r = run(
            "config/entity_registry/update",
            json!({"entity_id": "sensor.t", "new_entity_id": "sensor.outdoor", "name": "Outdoor"}),
        )
        .unwrap();
        assert_eq!(r["entity_entry"]["entity_id"], "sensor.outdoor");
        assert_eq!(r["entity_entry"]["name"], "Outdoor");
        let s = hass.states().get("sensor.outdoor").unwrap();
        assert_eq!(s.state, "4");
        assert_eq!(s.attributes["friendly_name"], "Outdoor");
        // The integration writes go to the new id.
        h.write("5", Default::default());
        assert_eq!(hass.states().get("sensor.outdoor").unwrap().state, "5");

        // An id in use, another domain, or a bad field: refused, and nothing changes.
        for msg in [
            json!({"entity_id": "sensor.outdoor", "new_entity_id": "sensor.u"}),
            json!({"entity_id": "sensor.outdoor", "new_entity_id": "light.outdoor"}),
            json!({"entity_id": "sensor.outdoor", "new_entity_id": "sensor.x", "icon": 5}),
        ] {
            let err = run("config/entity_registry/update", msg).unwrap_err();
            assert!(
                ["invalid_info", "invalid_format"].contains(&err.0),
                "{err:?}"
            );
        }
        assert!(hass.entities().get("sensor.outdoor").is_some());
        assert!(hass.entities().get("sensor.x").is_none());
        let missing = run(
            "config/entity_registry/update",
            json!({"entity_id": "sensor.nope", "new_entity_id": "sensor.y"}),
        )
        .unwrap_err();
        assert_eq!(missing.0, "not_found");
    }
}
