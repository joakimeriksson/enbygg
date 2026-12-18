//! Device registry: the physical things entities belong to (`core.device_registry` in HA's
//! `.storage` format). A hub's light with a dimmer and a battery sensor is one device with
//! three entities; the user puts the device in an area once and every entity follows.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::RwLock;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::ids::random_hex;
use crate::storage::Dirty;
use crate::time::Timestamp;

pub const STORAGE_KEY: &str = "core.device_registry";
const VERSION: (u32, u32) = (1, 12);

/// What an integration says about a device.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceInfo {
    /// `(integration, id)` pairs that identify the device; any one match finds it again.
    pub identifiers: Vec<(String, String)>,
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub sw_version: Option<String>,
    pub hw_version: Option<String>,
    pub serial_number: Option<String>,
    /// The room the device reports (a hub's room name). Used only when the device is new and
    /// the user has not picked an area: the area is created if missing.
    pub suggested_area: Option<String>,
}

impl DeviceInfo {
    pub fn new(platform: &str, id: &str) -> Self {
        Self {
            identifiers: vec![(platform.to_string(), id.to_string())],
            ..Default::default()
        }
    }

    pub fn name(mut self, name: &str) -> Self {
        self.name = Some(name.to_string());
        self
    }

    pub fn manufacturer(mut self, v: &str) -> Self {
        self.manufacturer = Some(v.to_string());
        self
    }

    pub fn model(mut self, v: &str) -> Self {
        self.model = Some(v.to_string());
        self
    }

    pub fn sw_version(mut self, v: &str) -> Self {
        self.sw_version = Some(v.to_string());
        self
    }

    pub fn suggested_area(mut self, v: &str) -> Self {
        self.suggested_area = Some(v.to_string());
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub id: String,
    pub identifiers: Vec<(String, String)>,
    pub name: Option<String>,
    pub name_by_user: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub sw_version: Option<String>,
    pub hw_version: Option<String>,
    pub serial_number: Option<String>,
    pub area_id: Option<String>,
    pub disabled: bool,
    pub labels: Vec<String>,
    pub created_at: Timestamp,
    pub modified_at: Timestamp,
}

impl Device {
    /// The name to show: the user's, else the integration's.
    pub fn display_name(&self) -> Option<&str> {
        self.name_by_user.as_deref().or(self.name.as_deref())
    }

    /// `DeviceEntry.json_repr` (`config/device_registry/list`).
    pub fn to_json(&self) -> Value {
        json!({
            "area_id": self.area_id,
            "configuration_url": null,
            "config_entries": [],
            "config_entries_subentries": {},
            "connections": [],
            "created_at": self.created_at.as_secs_f64(),
            "disabled_by": if self.disabled { Some("user") } else { None },
            "entry_type": null,
            "hw_version": self.hw_version,
            "id": self.id,
            "identifiers": self.identifiers.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "labels": self.labels,
            "manufacturer": self.manufacturer,
            "model": self.model,
            "model_id": null,
            "modified_at": self.modified_at.as_secs_f64(),
            "name_by_user": self.name_by_user,
            "name": self.name,
            "primary_config_entry": null,
            "serial_number": self.serial_number,
            "sw_version": self.sw_version,
            "via_device_id": null,
        })
    }

    fn to_storage(&self) -> Value {
        let mut v = self.to_json();
        v["created_at"] = self.created_at.to_iso().into();
        v["modified_at"] = self.modified_at.to_iso().into();
        v
    }

    fn from_storage(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let t = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .and_then(Timestamp::parse_iso)
                .unwrap_or_default()
        };
        let identifiers = v
            .get("identifiers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p.get(0)?.as_str()?.into(), p.get(1)?.as_str()?.into())))
            .collect();
        Some(Self {
            id: s("id")?,
            identifiers,
            name: s("name"),
            name_by_user: s("name_by_user"),
            manufacturer: s("manufacturer"),
            model: s("model"),
            sw_version: s("sw_version"),
            hw_version: s("hw_version"),
            serial_number: s("serial_number"),
            area_id: s("area_id"),
            disabled: v.get("disabled_by").is_some_and(|d| !d.is_null()),
            labels: v
                .get("labels")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            created_at: t("created_at"),
            modified_at: t("modified_at"),
        })
    }
}

/// What the user changes on a device; `None` leaves a field, `Some(None)` clears it.
#[derive(Debug, Clone, Default)]
pub struct DevicePatch {
    pub name_by_user: Option<Option<String>>,
    pub area_id: Option<Option<String>>,
    pub disabled: Option<bool>,
    pub labels: Option<Vec<String>>,
}

pub struct DeviceRegistry {
    devices: RwLock<BTreeMap<String, Device>>,
    pub(crate) dirty: Dirty,
}

impl DeviceRegistry {
    pub(crate) fn new(wake: Arc<Notify>) -> Self {
        Self {
            devices: RwLock::new(BTreeMap::new()),
            dirty: Dirty::new(wake),
        }
    }

    pub fn list(&self) -> Vec<Device> {
        let mut v: Vec<Device> = self.devices.read().values().cloned().collect();
        v.sort_by_key(|d| d.created_at);
        v
    }

    pub fn get(&self, id: &str) -> Option<Device> {
        self.devices.read().get(id).cloned()
    }

    /// The device with any of `info`'s identifiers, updated from `info`, or a new one. The
    /// second value is true when it is new. `area_for` turns a suggested room into an area id.
    pub fn get_or_create(
        &self,
        info: &DeviceInfo,
        area_for: impl FnOnce(&str) -> Option<String>,
    ) -> (Device, bool) {
        let mut devices = self.devices.write();
        let found = devices
            .values_mut()
            .find(|d| d.identifiers.iter().any(|i| info.identifiers.contains(i)));
        if let Some(d) = found {
            let before = d.clone();
            for i in &info.identifiers {
                if !d.identifiers.contains(i) {
                    d.identifiers.push(i.clone());
                }
            }
            let set = |field: &mut Option<String>, v: &Option<String>| {
                if v.is_some() && field != v {
                    field.clone_from(v);
                }
            };
            set(&mut d.name, &info.name);
            set(&mut d.manufacturer, &info.manufacturer);
            set(&mut d.model, &info.model);
            set(&mut d.sw_version, &info.sw_version);
            set(&mut d.hw_version, &info.hw_version);
            set(&mut d.serial_number, &info.serial_number);
            if *d != before {
                d.modified_at = Timestamp::now();
                self.dirty.mark();
            }
            return (d.clone(), false);
        }
        let now = Timestamp::now();
        let device = Device {
            id: random_hex(16),
            identifiers: info.identifiers.clone(),
            name: info.name.clone(),
            name_by_user: None,
            manufacturer: info.manufacturer.clone(),
            model: info.model.clone(),
            sw_version: info.sw_version.clone(),
            hw_version: info.hw_version.clone(),
            serial_number: info.serial_number.clone(),
            area_id: info.suggested_area.as_deref().and_then(area_for),
            disabled: false,
            labels: Vec::new(),
            created_at: now,
            modified_at: now,
        };
        devices.insert(device.id.clone(), device.clone());
        self.dirty.mark();
        (device, true)
    }

    /// Apply a user change; returns the device and the previous values of what changed (for
    /// `device_registry_updated`).
    pub fn update(
        &self,
        id: &str,
        p: DevicePatch,
    ) -> Option<(Device, serde_json::Map<String, Value>)> {
        let mut devices = self.devices.write();
        let d = devices.get_mut(id)?;
        let mut changes = serde_json::Map::new();
        if let Some(v) = p.name_by_user
            && d.name_by_user != v
        {
            changes.insert("name_by_user".into(), json!(d.name_by_user));
            d.name_by_user = v;
        }
        if let Some(v) = p.area_id
            && d.area_id != v
        {
            changes.insert("area_id".into(), json!(d.area_id));
            d.area_id = v;
        }
        if let Some(v) = p.disabled
            && d.disabled != v
        {
            changes.insert(
                "disabled_by".into(),
                json!(if d.disabled { Some("user") } else { None }),
            );
            d.disabled = v;
        }
        if let Some(v) = p.labels
            && d.labels != v
        {
            changes.insert("labels".into(), json!(d.labels));
            d.labels = v;
        }
        if !changes.is_empty() {
            d.modified_at = Timestamp::now();
            self.dirty.mark();
        }
        Some((d.clone(), changes))
    }

    pub fn remove(&self, id: &str) -> Option<Device> {
        let d = self.devices.write().remove(id)?;
        self.dirty.mark();
        Some(d)
    }

    /// Clear an area that was deleted; the ids of the devices that were in it.
    pub(crate) fn clear_area(&self, area_id: &str) -> Vec<String> {
        let mut changed = Vec::new();
        for d in self.devices.write().values_mut() {
            if d.area_id.as_deref() == Some(area_id) {
                d.area_id = None;
                d.modified_at = Timestamp::now();
                changed.push(d.id.clone());
            }
        }
        if !changed.is_empty() {
            self.dirty.mark();
        }
        changed
    }

    pub(crate) fn load(&self, data: &Value) {
        let mut devices = self.devices.write();
        for v in data
            .get("devices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(d) = Device::from_storage(v) {
                devices.insert(d.id.clone(), d);
            }
        }
    }

    pub(crate) fn storage(&self) -> (u32, u32, Value) {
        let devices: Vec<Value> = self.list().iter().map(Device::to_storage).collect();
        (
            VERSION.0,
            VERSION.1,
            json!({ "devices": devices, "deleted_devices": [] }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn found_again_by_identifier_and_updated() {
        let r = DeviceRegistry::new(Arc::new(Notify::new()));
        let info = DeviceInfo::new("dirigera", "abc")
            .name("Bulb")
            .manufacturer("IKEA")
            .suggested_area("Kitchen");
        let (d, new) = r.get_or_create(&info, |room| Some(room.to_lowercase()));
        assert!(new);
        assert_eq!(d.area_id.as_deref(), Some("kitchen"));
        r.dirty.take();
        // Same identifier: same device; a changed firmware version is taken over.
        let (again, new) = r.get_or_create(&info.clone().sw_version("2.0"), |_| None);
        assert!(!new);
        assert_eq!(again.id, d.id);
        assert_eq!(again.sw_version.as_deref(), Some("2.0"));
        assert!(r.dirty.take());
        // No change: nothing to save.
        r.get_or_create(&info.clone().sw_version("2.0"), |_| None);
        assert!(!r.dirty.take());

        let (up, changes) = r
            .update(
                &d.id,
                DevicePatch {
                    name_by_user: Some(Some("Kitchen bulb".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(up.display_name(), Some("Kitchen bulb"));
        assert_eq!(changes["name_by_user"], Value::Null);

        let (_, _, data) = r.storage();
        let r2 = DeviceRegistry::new(Arc::new(Notify::new()));
        r2.load(&data);
        assert_eq!(r2.list(), r.list());
        assert_eq!(r2.clear_area("kitchen"), vec![d.id.clone()]);
    }
}
