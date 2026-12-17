//! IKEA DIRIGERA hub: lights, plugs and sensors over the hub's local API.
//!
//! Setup is one line in `enbygg.toml` and a button press:
//!
//! ```toml
//! [[dirigera]]
//! host = "192.168.1.40"
//! ```
//!
//! On start, an unpaired hub asks for its action button to be pressed (or pair first with
//! `enbygg pair-dirigera HOST`). The token and the hub's certificate are kept in
//! `.storage/enbygg.dirigera`; later connections accept only that certificate. Devices appear as
//! typed entities named as in the IKEA app, and changes arrive live over the hub's event stream.
//! If the hub goes away, its entities become `unavailable` and enbygg reconnects with backoff.

pub mod client;
pub mod model;
pub mod pair;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use enbygg_core::domains::light::{self, Light, LightFeatures, LightHandle, TurnOn};
use enbygg_core::domains::sensor::{
    self, BinarySensorHandle, SensorHandle, SensorSpec, SensorValue, StateClass,
};
use enbygg_core::domains::switch::{self, Switch, SwitchHandle};
use enbygg_core::{EntityInfo, Hass, ServiceError, async_trait};
use serde_json::{Value, json};

pub use client::{Error, Hub};
use model::{Kind, SensorDef};
pub use pair::{Credentials, Store, pair};

const PLATFORM: &str = "dirigera";

/// Start the integration for each configured hub.
pub fn setup(hass: &Hass, hosts: &[String], storage_dir: PathBuf) {
    if hosts.is_empty() {
        return;
    }
    hass.mark_loaded(PLATFORM);
    for host in hosts {
        let (hass, host, store) = (hass.clone(), host.clone(), Store::new(&storage_dir));
        tokio::spawn(async move {
            let creds = match store.get(&host) {
                Some(c) => c,
                None => match pair_at_start(&host, &store).await {
                    Some(c) => c,
                    None => return,
                },
            };
            let hub = Hub::new(&host, Some(creds.token), Some(creds.fingerprint));
            run(hass, hub).await;
        });
    }
}

/// Wait for the button press, in windows of five minutes, until paired.
async fn pair_at_start(host: &str, store: &Store) -> Option<Credentials> {
    loop {
        let result = pair::pair(host, "enbygg", Duration::from_secs(300), || {
            tracing::warn!(
                "DIRIGERA at {host} is not paired yet: press the action button on the bottom of the hub"
            );
        })
        .await;
        match result {
            Ok(c) => {
                match store.save(host, &c) {
                    Ok(()) => tracing::info!("DIRIGERA at {host}: paired"),
                    Err(e) => tracing::error!("DIRIGERA at {host}: paired, but saving failed: {e}"),
                }
                return Some(c);
            }
            Err(e) => {
                tracing::warn!("DIRIGERA at {host}: {e}");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

/// Run against a hub until its credentials stop working.
pub async fn run(hass: Hass, hub: Hub) {
    let mut devices = Devices::default();
    let mut backoff = Duration::from_secs(1);
    let mut connected_once = false;
    loop {
        match session(&hass, &hub, &mut devices).await {
            Ok(()) => {
                backoff = Duration::from_secs(1);
                connected_once = true;
                tracing::warn!(
                    "DIRIGERA at {}: event stream ended; reconnecting",
                    hub.host()
                );
            }
            Err(e @ (Error::Unauthorized | Error::CertificateChanged)) => {
                tracing::error!(
                    "DIRIGERA at {}: {e} (enbygg pair-dirigera {})",
                    hub.host(),
                    hub.host()
                );
                devices.all_unavailable();
                return;
            }
            Err(e) => {
                if connected_once || backoff == Duration::from_secs(1) {
                    tracing::warn!("DIRIGERA at {}: {e}; retrying", hub.host());
                }
            }
        }
        devices.all_unavailable();
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

/// One connection: fetch devices, then follow events until the stream ends.
async fn session(hass: &Hass, hub: &Hub, devices: &mut Devices) -> Result<(), Error> {
    let mut events = hub.events().await?;
    let list = hub.devices().await?;
    let n = devices.reconcile(hass, hub, list);
    tracing::info!("DIRIGERA at {}: connected, {n} entities", hub.host());
    while let Some(ev) = events.next().await {
        let data = ev.get("data").cloned().unwrap_or(Value::Null);
        match ev.get("type").and_then(Value::as_str).unwrap_or_default() {
            "deviceStateChanged" => devices.changed(&data),
            "deviceAdded" | "deviceConfigurationChanged" => {
                let list = hub.devices().await?;
                devices.reconcile(hass, hub, list);
            }
            "deviceRemoved" => {
                if let Some(id) = model::id(&data) {
                    devices.unavailable(id);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

enum Ent {
    Light(LightHandle),
    Switch(SwitchHandle),
    Binary(BinarySensorHandle, &'static str),
    Sensor(SensorHandle, &'static SensorDef),
}

struct Device {
    json: Value,
    ents: Vec<Ent>,
}

#[derive(Default)]
struct Devices {
    by_id: HashMap<String, Device>,
    warned: std::collections::HashSet<String>,
}

impl Devices {
    /// Create entities for new devices and publish every device's state. Returns the number of
    /// entities.
    fn reconcile(&mut self, hass: &Hass, hub: &Hub, list: Vec<Value>) -> usize {
        for dev in list {
            let Some(id) = model::id(&dev).map(str::to_string) else {
                continue;
            };
            if let Some(t) = model::unsupported(&dev)
                && self.warned.insert(t.to_string())
            {
                tracing::info!("DIRIGERA: {t} devices are not supported yet");
            }
            match self.by_id.get_mut(&id) {
                Some(d) => d.json = dev,
                None => {
                    let ents = create(hass, hub, &id, &dev);
                    self.by_id.insert(id.clone(), Device { json: dev, ents });
                }
            }
            if let Some(d) = self.by_id.get(&id) {
                publish(d);
            }
        }
        self.by_id.values().map(|d| d.ents.len()).sum()
    }

    fn changed(&mut self, data: &Value) {
        let Some(d) = model::id(data).and_then(|id| self.by_id.get_mut(id)) else {
            return;
        };
        model::merge(&mut d.json, data);
        publish(d);
    }

    fn unavailable(&self, id: &str) {
        if let Some(d) = self.by_id.get(id) {
            for e in &d.ents {
                entity(e).set_unavailable();
            }
        }
    }

    fn all_unavailable(&self) {
        for id in self.by_id.keys() {
            self.unavailable(id);
        }
    }
}

fn entity(e: &Ent) -> &enbygg_core::EntityHandle {
    match e {
        Ent::Light(h) => h.entity(),
        Ent::Switch(h) => h.entity(),
        Ent::Binary(h, _) => h.entity(),
        Ent::Sensor(h, _) => h.entity(),
    }
}

fn create(hass: &Hass, hub: &Hub, id: &str, dev: &Value) -> Vec<Ent> {
    let name = model::name(dev);
    let mut out = Vec::new();
    for (key, kind) in model::entities(dev) {
        let unique = if key.is_empty() {
            id.to_string()
        } else {
            format!("{id}:{key}")
        };
        let info = EntityInfo::new(PLATFORM, &unique);
        let result = match kind {
            Kind::Light(features) => add_light(hass, hub, id, info.name(&name), features),
            Kind::Switch => {
                let mut handle = None;
                switch::add(hass, info.name(&name), |h| {
                    handle = Some(h.clone());
                    Arc::new(DirigeraSwitch {
                        hub: hub.clone(),
                        id: id.to_string(),
                    })
                })
                .map(|_| handle.map(Ent::Switch))
            }
            Kind::Binary { class, attribute } => {
                sensor::add_binary(hass, info.name(&name).device_class(class))
                    .map(|h| Some(Ent::Binary(h, attribute)))
            }
            Kind::Sensor(def) => {
                let mut info = info.name(&format!("{name} {}", def.suffix));
                if let Some(c) = def.device_class {
                    info = info.device_class(c);
                }
                let state_class = if def.attribute == "totalEnergyConsumed" {
                    StateClass::TotalIncreasing
                } else {
                    StateClass::Measurement
                };
                sensor::add(
                    hass,
                    info,
                    SensorSpec {
                        unit_of_measurement: def.unit.map(str::to_string),
                        state_class: Some(state_class),
                        precision: def.precision,
                    },
                )
                .map(|h| Some(Ent::Sensor(h, def)))
            }
        };
        match result {
            Ok(Some(e)) => out.push(e),
            Ok(None) => {}
            Err(e) => tracing::warn!("DIRIGERA: {name}: {e}"),
        }
    }
    for domain in ["light", "switch", "sensor", "binary_sensor"] {
        hass.mark_loaded(&format!("{PLATFORM}.{domain}"));
    }
    out
}

fn add_light(
    hass: &Hass,
    hub: &Hub,
    id: &str,
    info: EntityInfo,
    features: LightFeatures,
) -> Result<Option<Ent>, enbygg_core::entity_id::InvalidEntityId> {
    let mut handle = None;
    light::add(hass, info, features, |h| {
        handle = Some(h.clone());
        Arc::new(DirigeraLight {
            hub: hub.clone(),
            id: id.to_string(),
        })
    })?;
    Ok(handle.map(Ent::Light))
}

fn publish(d: &Device) {
    let dev = &d.json;
    for e in &d.ents {
        if !model::reachable(dev) {
            entity(e).set_unavailable();
            continue;
        }
        match e {
            Ent::Light(h) => h.update(&model::light_state(dev, h.features())),
            Ent::Switch(h) => h.update(model::bool_attr(dev, "isOn")),
            Ent::Binary(h, attr) => h.set(model::bool_attr(dev, attr)),
            Ent::Sensor(h, def) => h.set(match model::num_attr(dev, def.attribute) {
                Some(n) => SensorValue::Number(n),
                None => SensorValue::Unknown,
            }),
        }
    }
}

fn failed(e: Error) -> ServiceError {
    ServiceError::Failed(format!("DIRIGERA: {e}"))
}

struct DirigeraLight {
    hub: Hub,
    id: String,
}

#[async_trait]
impl Light for DirigeraLight {
    async fn turn_on(&self, p: TurnOn) -> Result<(), ServiceError> {
        // One attribute per request, as the hub expects; on first so level changes are visible.
        self.hub
            .set(&self.id, json!({"isOn": true}))
            .await
            .map_err(failed)?;
        if let Some(b) = p.brightness {
            let level = model::level_from_brightness(b);
            self.hub
                .set(&self.id, json!({"lightLevel": level}))
                .await
                .map_err(failed)?;
        }
        if let Some(k) = p.color_temp_kelvin {
            self.hub
                .set(&self.id, json!({"colorTemperature": k}))
                .await
                .map_err(failed)?;
        }
        Ok(())
    }

    async fn turn_off(&self, _transition: Option<f32>) -> Result<(), ServiceError> {
        self.hub
            .set(&self.id, json!({"isOn": false}))
            .await
            .map_err(failed)
    }
}

struct DirigeraSwitch {
    hub: Hub,
    id: String,
}

#[async_trait]
impl Switch for DirigeraSwitch {
    async fn turn_on(&self) -> Result<(), ServiceError> {
        self.hub
            .set(&self.id, json!({"isOn": true}))
            .await
            .map_err(failed)
    }

    async fn turn_off(&self) -> Result<(), ServiceError> {
        self.hub
            .set(&self.id, json!({"isOn": false}))
            .await
            .map_err(failed)
    }
}
