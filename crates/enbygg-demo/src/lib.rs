//! Demo integration: three lights, a switch, sensors that drift and a door that opens now and
//! then. It is also the reference for writing an integration against the typed domains.

use std::sync::Arc;
use std::time::Duration;

use enbygg_core::domains::light::{self, Light, LightFeatures, LightHandle, LightState, TurnOn};
use enbygg_core::domains::sensor::{self, SensorSpec, SensorValue, StateClass};
use enbygg_core::domains::switch::{self, Switch, SwitchHandle};
use enbygg_core::entity_id::InvalidEntityId;
use enbygg_core::ids::random_f64;
use enbygg_core::{DeviceInfo, EntityHandle, EntityInfo, Hass, ServiceError, async_trait};
use parking_lot::Mutex;

pub const PLATFORM: &str = "demo";

struct DemoLight {
    handle: LightHandle,
    state: Mutex<LightState>,
}

impl DemoLight {
    fn new(handle: LightHandle, state: LightState) -> Arc<Self> {
        handle.update(&state);
        Arc::new(Self {
            handle,
            state: Mutex::new(state),
        })
    }

    fn apply(&self, f: impl FnOnce(&mut LightState)) {
        let snapshot = {
            let mut s = self.state.lock();
            f(&mut s);
            s.clone()
        };
        self.handle.update(&snapshot);
    }
}

#[async_trait]
impl Light for DemoLight {
    async fn turn_on(&self, p: TurnOn) -> Result<(), ServiceError> {
        let dimmable = self.handle.features().supports_brightness();
        self.apply(|s| {
            s.is_on = Some(true);
            if dimmable {
                s.brightness = p.brightness.or(s.brightness).or(Some(255));
            }
            if let Some(k) = p.color_temp_kelvin {
                s.color_temp_kelvin = Some(k);
            }
        });
        Ok(())
    }

    async fn turn_off(&self, _transition: Option<f32>) -> Result<(), ServiceError> {
        self.apply(|s| s.is_on = Some(false));
        Ok(())
    }
}

struct DemoSwitch {
    handle: SwitchHandle,
}

#[async_trait]
impl Switch for DemoSwitch {
    async fn turn_on(&self) -> Result<(), ServiceError> {
        self.handle.update(Some(true));
        Ok(())
    }

    async fn turn_off(&self) -> Result<(), ServiceError> {
        self.handle.update(Some(false));
        Ok(())
    }
}

/// Add the demo entities and start their background updates.
pub fn setup(hass: &Hass) -> Result<(), InvalidEntityId> {
    let info = |id: &str, name: &str| EntityInfo::new(PLATFORM, id).name(name);
    let device = |id: &str, name: &str, room: &str| {
        DeviceInfo::new(PLATFORM, id)
            .name(name)
            .manufacturer("enbygg")
            .model("Demo device")
            .suggested_area(room)
    };

    light::add(
        hass,
        info("light_kitchen", "Kitchen Ceiling").device(device(
            "light_kitchen",
            "Kitchen Ceiling",
            "Kitchen",
        )),
        LightFeatures::color_temp(2200, 6500),
        |h| {
            DemoLight::new(
                h,
                LightState {
                    is_on: Some(true),
                    brightness: Some(180),
                    color_mode: None,
                    color_temp_kelvin: Some(3000),
                },
            )
        },
    )?;
    light::add(
        hass,
        info("light_living", "Living Room Lamp").device(device(
            "light_living",
            "Living Room Lamp",
            "Living Room",
        )),
        LightFeatures::brightness(),
        |h| {
            DemoLight::new(
                h,
                LightState {
                    is_on: Some(false),
                    brightness: Some(120),
                    ..Default::default()
                },
            )
        },
    )?;
    light::add(
        hass,
        info("light_hall", "Hallway").device(device("light_hall", "Hallway", "Hallway")),
        LightFeatures::onoff(),
        |h| {
            DemoLight::new(
                h,
                LightState {
                    is_on: Some(false),
                    ..Default::default()
                },
            )
        },
    )?;
    switch::add(
        hass,
        info("switch_coffee", "Coffee Maker")
            .device(device("switch_coffee", "Coffee Maker", "Kitchen"))
            .icon("mdi:coffee-maker"),
        |h| {
            h.update(Some(false));
            Arc::new(DemoSwitch { handle: h })
        },
    )?;

    let temperature = sensor::add(
        hass,
        info("sensor_outdoor_temp", "Outdoor Temperature").device_class("temperature"),
        SensorSpec {
            unit_of_measurement: Some("°C".into()),
            state_class: Some(StateClass::Measurement),
            precision: Some(1),
        },
    )?;
    let humidity = sensor::add(
        hass,
        info("sensor_living_humidity", "Living Room Humidity")
            .device(device(
                "sensor_living_humidity",
                "Living Room Humidity",
                "Living Room",
            ))
            .device_class("humidity"),
        SensorSpec {
            unit_of_measurement: Some("%".into()),
            state_class: Some(StateClass::Measurement),
            precision: Some(0),
        },
    )?;
    let door = sensor::add_binary(
        hass,
        info("binary_front_door", "Front Door")
            .device(device("binary_front_door", "Front Door", "Hallway"))
            .device_class("door"),
    )?;

    let motion = sensor::add_binary(
        hass,
        info("binary_hall_motion", "Hallway Motion")
            .device(device("binary_hall_motion", "Hallway Motion", "Hallway"))
            .device_class("motion"),
    )?;
    motion.set(Some(false));
    // A household member, so rules can use `nobody home`.
    let person = EntityHandle::register(
        hass,
        "person",
        EntityInfo::new(PLATFORM, "person_alex")
            .name("Alex")
            .icon("mdi:account"),
    )?;
    let set_person = move |home: bool| {
        let mut a = enbygg_core::Attributes::new();
        a.insert("source".into(), serde_json::json!("demo"));
        person.write(if home { "home" } else { "not_home" }, a);
    };
    set_person(true);
    register_notify(hass, "phone");

    let mut temp = 4.0;
    let mut hum = 42.0;
    temperature.set(SensorValue::Number(temp));
    humidity.set(SensorValue::Number(hum));
    door.set(Some(false));

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        let mut door_open = false;
        let mut motion_left = 0u32;
        let mut away_left = 0u32;
        loop {
            tick.tick().await;
            // Someone walks through the hallway every few minutes; motion clears after 30 s.
            if motion_left > 0 {
                motion_left -= 1;
                if motion_left == 0 {
                    motion.set(Some(false));
                }
            } else if random_f64() < 1.0 / 18.0 {
                motion_left = 3;
                motion.set(Some(true));
            }
            // Alex goes out now and then, for about ten minutes.
            if away_left > 0 {
                away_left -= 1;
                if away_left == 0 {
                    set_person(true);
                }
            } else if random_f64() < 1.0 / 180.0 {
                away_left = 60;
                set_person(false);
            }
            temp = (temp + (random_f64() - 0.5) * 0.4).clamp(-25.0, 35.0);
            hum = (hum + (random_f64() - 0.5) * 2.0).clamp(20.0, 80.0);
            temperature.set(SensorValue::Number(temp));
            humidity.set(SensorValue::Number(hum));
            // About once a minute the door changes.
            if random_f64() < 1.0 / 6.0 {
                door_open = !door_open;
                door.set(Some(door_open));
            }
        }
    });

    hass.mark_loaded(PLATFORM);
    for domain in [
        "light",
        "switch",
        "sensor",
        "binary_sensor",
        "person",
        "notify",
    ] {
        hass.mark_loaded(&format!("{PLATFORM}.{domain}"));
    }
    hass.mark_loaded("notify");
    tracing::info!("demo: 3 lights, 1 switch, 4 sensors, 1 person, notify.phone");
    Ok(())
}

/// `notify.<name>`: the demo has no phone, so messages go to the log.
fn register_notify(hass: &Hass, name: &str) {
    let target = name.to_string();
    let bus_hass = hass.clone();
    hass.register_service(
        "notify",
        name,
        serde_json::json!({
            "name": format!("Send a notification to {name}"),
            "description": "",
            "fields": {"message": {"required": true, "selector": {"text": {}}}, "title": {"selector": {"text": {}}}},
        }),
        enbygg_core::service::SupportsResponse::None,
        enbygg_core::service::handler(move |call| {
            let (target, hass) = (target.clone(), bus_hass.clone());
            async move {
                let message = call.data.get("message").and_then(|m| m.as_str()).unwrap_or_default().to_string();
                tracing::info!("notify.{target}: {message}");
                hass.bus().fire_json(
                    "enbygg_notification",
                    serde_json::json!({"target": target, "message": message}),
                    call.context.clone(),
                );
                Ok(None)
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use enbygg_core::{Context, CoreConfig, ServiceData};

    fn data(pairs: &[(&str, &str)]) -> ServiceData {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), (*v).into()))
            .collect()
    }

    #[tokio::test]
    async fn demo_entities_respond_to_services() {
        let hass = Hass::new(CoreConfig::default());
        enbygg_core::domains::setup(&hass);
        setup(&hass).unwrap();
        assert_eq!(
            hass.states().get("light.kitchen_ceiling").unwrap().state,
            "on"
        );
        assert_eq!(
            hass.states().get("switch.coffee_maker").unwrap().state,
            "off"
        );
        assert_eq!(
            hass.states().get("binary_sensor.front_door").unwrap().state,
            "off"
        );
        assert_eq!(
            hass.states()
                .get("sensor.outdoor_temperature")
                .unwrap()
                .state,
            "4.0"
        );

        let d: ServiceData = data(&[("entity_id", "light.living_room_lamp")]);
        hass.call_service("light", "toggle", d, Context::default(), false)
            .await
            .unwrap();
        let lamp = hass.states().get("light.living_room_lamp").unwrap();
        assert_eq!(lamp.state, "on");
        assert_eq!(lamp.attributes["brightness"], 120);

        let d = data(&[("entity_id", "switch.coffee_maker")]);
        hass.call_service("switch", "turn_on", d, Context::default(), false)
            .await
            .unwrap();
        assert_eq!(
            hass.states().get("switch.coffee_maker").unwrap().state,
            "on"
        );
    }
}
