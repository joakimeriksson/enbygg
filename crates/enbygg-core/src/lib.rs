//! enbygg kernel: event bus, state machine, service registry, entity registry and typed entity
//! domains. Nothing here knows about HTTP or HA's JSON wire format beyond `as_dict`-style
//! helpers; the API layer lives in `enbygg-ha-api`.

pub mod areas;
pub mod bus;
pub mod config;
pub mod context;
pub mod devices;
pub mod domains;
pub mod entity;
pub mod entity_id;
pub mod hass;
pub mod ids;
pub mod registry;
pub mod service;
pub mod state;
pub mod storage;
pub mod time;

pub use bus::{Event, EventBus, EventData};
pub use config::{CoreConfig, UnitSystem};
pub use context::Context;
pub use devices::DeviceInfo;
pub use entity::{EntityHandle, EntityInfo};
pub use entity_id::EntityId;
pub use hass::{Hass, merge_target};
pub use service::{ServiceData, ServiceError, ServiceResult};
pub use state::{Attributes, State};
pub use time::Timestamp;

/// Re-exported so integrations implement domain traits with the same macro version.
pub use async_trait::async_trait;

#[cfg(test)]
mod tests {
    //! Kernel-level flow: an integration's light, driven through services.

    use std::sync::Arc;

    use parking_lot::Mutex;
    use serde_json::json;

    use super::*;
    use crate::domains::light::{self, Light, LightFeatures, LightHandle, LightState, TurnOn};

    struct TestLight {
        handle: LightHandle,
        state: Mutex<LightState>,
    }

    #[async_trait]
    impl Light for TestLight {
        async fn turn_on(&self, p: TurnOn) -> Result<(), ServiceError> {
            let s = {
                let mut s = self.state.lock();
                s.is_on = Some(true);
                s.brightness = p.brightness.or(s.brightness).or(Some(255));
                s.clone()
            };
            self.handle.update(&s);
            Ok(())
        }

        async fn turn_off(&self, _: Option<f32>) -> Result<(), ServiceError> {
            let s = {
                let mut s = self.state.lock();
                s.is_on = Some(false);
                s.clone()
            };
            self.handle.update(&s);
            Ok(())
        }
    }

    #[test]
    fn registries_survive_a_restart() {
        use crate::registry::EntityPatch;
        let dir = tempfile::tempdir().unwrap();
        let info = || {
            EntityInfo::new("test", "t1")
                .name("Temp")
                .device(DeviceInfo::new("test", "d1").name("Thermometer"))
        };
        let first = Hass::new(CoreConfig::default());
        first.enable_storage(storage::Store::new(dir.path()));
        let h = EntityHandle::register(&first, "sensor", info()).unwrap();
        h.write("21", Attributes::new());
        let area = first.create_area("Attic", Default::default()).unwrap();
        first.update_entity(
            "sensor.temp",
            EntityPatch {
                name: Some(Some("Attic temperature".into())),
                area_id: Some(Some(area.area_id.clone())),
                ..Default::default()
            },
        );
        first.flush();

        let second = Hass::new(CoreConfig::default());
        second.enable_storage(storage::Store::new(dir.path()));
        // Known before the integration is back: unavailable, with the user's name.
        let s = second.states().get("sensor.temp").unwrap();
        assert_eq!(s.state, "unavailable");
        assert_eq!(s.attributes["friendly_name"], "Attic temperature");
        assert_eq!(s.attributes["restored"], true);
        // The integration comes back: same id, the user's name and area kept.
        let h = EntityHandle::register(&second, "sensor", info()).unwrap();
        assert_eq!(h.entity_id().as_str(), "sensor.temp");
        h.write("22", Attributes::new());
        let s = second.states().get("sensor.temp").unwrap();
        assert_eq!(s.attributes["friendly_name"], "Attic temperature");
        assert!(s.attributes.get("restored").is_none());
        let e = second.entities().get("sensor.temp").unwrap();
        assert_eq!(e.area_id.as_deref(), Some("attic"));
        assert_eq!(second.devices().list().len(), 1);
        assert_eq!(second.areas().list().len(), 1);
    }

    fn data(v: serde_json::Value) -> ServiceData {
        v.as_object().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn services_drive_a_light() {
        let hass = Hass::new(CoreConfig::default());
        domains::setup(&hass);
        light::add(
            &hass,
            EntityInfo::new("test", "l1").name("Kitchen"),
            LightFeatures::brightness(),
            |handle| {
                let l = Arc::new(TestLight {
                    handle,
                    state: Mutex::new(LightState {
                        is_on: Some(false),
                        ..Default::default()
                    }),
                });
                l.handle.update(&l.state.lock());
                l
            },
        )
        .unwrap();
        assert_eq!(hass.states().get("light.kitchen").unwrap().state, "off");

        let user_ctx = Context::new(Some("user1".into()));
        hass.call_service(
            "light",
            "turn_on",
            data(json!({"entity_id": "light.kitchen", "brightness_pct": 100})),
            user_ctx.clone(),
            false,
        )
        .await
        .unwrap();
        let s = hass.states().get("light.kitchen").unwrap();
        assert_eq!(s.state, "on");
        assert_eq!(s.attributes["brightness"], 255);
        // The write is attributed to the call.
        assert_eq!(s.context, user_ctx);

        hass.call_service(
            "homeassistant",
            "toggle",
            data(json!({"entity_id": ["light.kitchen"]})),
            Context::default(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(hass.states().get("light.kitchen").unwrap().state, "off");

        let bad = hass
            .call_service(
                "light",
                "turn_on",
                data(json!({"entity_id": "light.kitchen", "brightness": 999})),
                Context::default(),
                false,
            )
            .await;
        assert!(matches!(bad, Err(ServiceError::Invalid(_))));
    }
}
