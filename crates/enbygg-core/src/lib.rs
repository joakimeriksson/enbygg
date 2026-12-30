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
pub use hass::{Hass, RenameError, merge_target};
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

    #[tokio::test]
    async fn a_renamed_light_keeps_working_under_its_new_id() {
        let hass = Hass::new(CoreConfig::default());
        domains::setup(&hass);
        let light = light::add(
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
        let mut events = hass.bus().subscribe_lossless();

        let e = hass
            .rename_entity("light.kitchen", "light.kitchen_ceiling")
            .unwrap();
        assert_eq!(e.entity_id.as_str(), "light.kitchen_ceiling");
        assert!(hass.states().get("light.kitchen").is_none());
        assert_eq!(
            hass.states().get("light.kitchen_ceiling").unwrap().state,
            "off"
        );
        assert!(hass.entities().get("light.kitchen").is_none());
        // The registry tells listeners first, naming the old id, as HA does.
        let first = events.recv().await.unwrap();
        assert_eq!(&*first.event_type, "entity_registry_updated");
        let EventData::Json(d) = &first.data else {
            panic!("json event")
        };
        assert_eq!(d["old_entity_id"], "light.kitchen");
        assert_eq!(d["entity_id"], "light.kitchen_ceiling");

        // Commands reach the light under its new id, with its features, and its writes land there.
        hass.call_service(
            "light",
            "turn_on",
            data(json!({"entity_id": "light.kitchen_ceiling", "brightness_pct": 50})),
            Context::default(),
            false,
        )
        .await
        .unwrap();
        let s = hass.states().get("light.kitchen_ceiling").unwrap();
        assert_eq!(s.state, "on");
        assert_eq!(s.attributes["brightness"], 128);
        assert!(hass.states().get("light.kitchen").is_none());
        assert_eq!(
            light.handle.entity().entity_id().as_str(),
            "light.kitchen_ceiling"
        );
        let old = hass
            .call_service(
                "light",
                "turn_off",
                data(json!({"entity_id": "light.kitchen"})),
                Context::default(),
                false,
            )
            .await;
        assert!(old.is_ok());
        assert_eq!(
            hass.states().get("light.kitchen_ceiling").unwrap().state,
            "on"
        );

        // The integration registering again (after a restart) gets the new id.
        let again = EntityHandle::register(&hass, "light", EntityInfo::new("test", "l1")).unwrap();
        assert_eq!(again.entity_id().as_str(), "light.kitchen_ceiling");
    }

    #[test]
    fn a_rename_is_refused_when_it_cannot_be_done() {
        use crate::hass::RenameError;
        let hass = Hass::new(CoreConfig::default());
        let a = EntityHandle::register(&hass, "sensor", EntityInfo::new("test", "a").name("A"))
            .unwrap();
        a.write("1", Attributes::new());
        let b = EntityHandle::register(&hass, "sensor", EntityInfo::new("test", "b").name("B"))
            .unwrap();
        b.write("2", Attributes::new());
        // A state with no registry entry holds its id too.
        hass.states()
            .set(
                EntityId::parse("sensor.c").unwrap(),
                "3",
                Attributes::new(),
                false,
                Context::default(),
            )
            .unwrap();
        assert_eq!(
            hass.rename_entity("sensor.a", "sensor.b"),
            Err(RenameError::Taken)
        );
        assert_eq!(
            hass.rename_entity("sensor.a", "sensor.c"),
            Err(RenameError::Taken)
        );
        assert_eq!(
            hass.rename_entity("sensor.a", "switch.a"),
            Err(RenameError::OtherDomain("sensor".into()))
        );
        assert_eq!(
            hass.rename_entity("sensor.a", "sensor.Not OK"),
            Err(RenameError::Invalid)
        );
        assert_eq!(
            hass.rename_entity("sensor.nope", "sensor.x"),
            Err(RenameError::NotFound)
        );
        assert_eq!(hass.states().get("sensor.a").unwrap().state, "1");
        // Renaming to the same id changes nothing.
        assert!(hass.rename_entity("sensor.a", "sensor.a").is_ok());
        assert_eq!(a.entity_id().as_str(), "sensor.a");
    }

    #[test]
    fn a_kept_entity_with_no_integration_can_be_renamed() {
        let hass = Hass::new(CoreConfig::default());
        let h = EntityHandle::register(&hass, "sensor", EntityInfo::new("test", "t").name("T"))
            .unwrap();
        h.write("5", Attributes::new());
        drop(h);
        hass.release_entity("sensor.t");
        hass.rename_entity("sensor.t", "sensor.outdoor").unwrap();
        let s = hass.states().get("sensor.outdoor").unwrap();
        assert_eq!(s.state, "unavailable");
        assert_eq!(s.attributes["restored"], true);
        // When the integration comes back it takes the placeholder under the new id.
        let h = EntityHandle::register(&hass, "sensor", EntityInfo::new("test", "t").name("T"))
            .unwrap();
        assert_eq!(h.entity_id().as_str(), "sensor.outdoor");
        h.write("6", Attributes::new());
        assert_eq!(hass.states().get("sensor.outdoor").unwrap().state, "6");
    }
}
