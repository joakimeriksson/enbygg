//! Entities as plugins describe them. These mirror enbygg's typed domains; the host turns them
//! into HA entities, so a plugin never builds HA attribute JSON itself.

use serde::{Deserialize, Serialize};

/// One entity. `key` is the plugin's own stable id for it (a device id, `meter:power`, …);
/// it keeps the entity's `entity_id` and user settings across restarts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntityDesc {
    pub key: String,
    pub name: String,
    pub kind: Kind,
    #[serde(default)]
    pub icon: Option<String>,
    /// Shown under the device's diagnostics, not on dashboards (battery, signal, …).
    #[serde(default)]
    pub diagnostic: bool,
    /// The device this entity belongs to. Entities with the same device key are grouped.
    #[serde(default)]
    pub device: Option<DeviceDesc>,
}

/// A physical device. `key` is the plugin's own stable id for it; `room` is where the device
/// says it is (a hub's room name), and becomes the device's area when it is first seen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DeviceDesc {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub manufacturer: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub sw_version: Option<String>,
    #[serde(default)]
    pub serial_number: Option<String>,
    #[serde(default)]
    pub room: Option<String>,
}

impl DeviceDesc {
    pub fn new(key: &str, name: &str) -> Self {
        Self {
            key: key.into(),
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn manufacturer(mut self, v: &str) -> Self {
        self.manufacturer = Some(v.into());
        self
    }

    pub fn model(mut self, v: &str) -> Self {
        self.model = Some(v.into());
        self
    }

    pub fn sw_version(mut self, v: &str) -> Self {
        self.sw_version = Some(v.into());
        self
    }

    pub fn serial_number(mut self, v: &str) -> Self {
        self.serial_number = Some(v.into());
        self
    }

    pub fn room(mut self, v: &str) -> Self {
        self.room = Some(v.into());
        self
    }
}

impl EntityDesc {
    pub fn new(key: &str, name: &str, kind: Kind) -> Self {
        Self {
            key: key.into(),
            name: name.into(),
            kind,
            icon: None,
            diagnostic: false,
            device: None,
        }
    }

    pub fn device(mut self, device: DeviceDesc) -> Self {
        self.device = Some(device);
        self
    }

    pub fn icon(mut self, icon: &str) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn diagnostic(mut self) -> Self {
        self.diagnostic = true;
        self
    }

    // Sensor refinements; no-ops on other kinds.

    pub fn device_class(mut self, class: &str) -> Self {
        match &mut self.kind {
            Kind::Sensor { device_class, .. } | Kind::BinarySensor { device_class } => {
                *device_class = Some(class.into())
            }
            _ => {}
        }
        self
    }

    pub fn unit(mut self, u: &str) -> Self {
        if let Kind::Sensor { unit, .. } = &mut self.kind {
            *unit = Some(u.into());
        }
        self
    }

    pub fn state_class(mut self, c: StateClass) -> Self {
        if let Kind::Sensor { state_class, .. } = &mut self.kind {
            *state_class = Some(c);
        }
        self
    }

    pub fn precision(mut self, p: u8) -> Self {
        if let Kind::Sensor { precision, .. } = &mut self.kind {
            *precision = Some(p);
        }
        self
    }
}

/// A numeric (or text) `sensor`. Refine with [`EntityDesc::device_class`], `unit`, … .
pub fn sensor(key: &str, name: &str) -> EntityDesc {
    EntityDesc::new(
        key,
        name,
        Kind::Sensor {
            device_class: None,
            unit: None,
            state_class: None,
            precision: None,
        },
    )
}

pub fn binary_sensor(key: &str, name: &str, device_class: Option<&str>) -> EntityDesc {
    EntityDesc::new(
        key,
        name,
        Kind::BinarySensor {
            device_class: device_class.map(str::to_string),
        },
    )
}

pub fn switch(key: &str, name: &str) -> EntityDesc {
    EntityDesc::new(key, name, Kind::Switch)
}

/// A select with these options.
pub fn select(key: &str, name: &str, options: &[&str]) -> EntityDesc {
    EntityDesc::new(
        key,
        name,
        Kind::Select {
            options: options.iter().map(|o| o.to_string()).collect(),
        },
    )
}

pub fn light(
    key: &str,
    name: &str,
    brightness: bool,
    color_temp: Option<(u32, u32)>,
) -> EntityDesc {
    EntityDesc::new(
        key,
        name,
        Kind::Light {
            brightness,
            color_temp_kelvin: color_temp,
        },
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "domain", rename_all = "snake_case")]
pub enum Kind {
    Light {
        brightness: bool,
        /// `(min, max)` kelvin, when the colour temperature can be set.
        color_temp_kelvin: Option<(u32, u32)>,
    },
    Switch,
    BinarySensor {
        device_class: Option<String>,
    },
    Sensor {
        device_class: Option<String>,
        unit: Option<String>,
        state_class: Option<StateClass>,
        /// Decimals to show.
        precision: Option<u8>,
    },
    /// One of a fixed list of options (a fan level, a mode). Its state is
    /// [`EntityState::Text`]; picking an option arrives as [`Command::SelectOption`].
    Select {
        options: Vec<String>,
    },
    /// Something that delivers messages (`notify.phone`). Messages arrive as
    /// [`Command::SendMessage`]; it has no state to publish.
    Notify,
}

impl Kind {
    /// The HA domain this becomes.
    pub fn domain(&self) -> &'static str {
        match self {
            Kind::Light { .. } => "light",
            Kind::Switch => "switch",
            Kind::BinarySensor { .. } => "binary_sensor",
            Kind::Sensor { .. } => "sensor",
            Kind::Select { .. } => "select",
            Kind::Notify => "notify",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateClass {
    Measurement,
    Total,
    TotalIncreasing,
}

/// A state to publish. `None` values are HA's `unknown`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntityState {
    /// For lights. `brightness` is 0–255.
    Light {
        on: Option<bool>,
        #[serde(default)]
        brightness: Option<u8>,
        #[serde(default)]
        color_temp_kelvin: Option<u32>,
    },
    /// For switches and binary sensors.
    On {
        on: Option<bool>,
    },
    Number {
        value: Option<f64>,
    },
    Text {
        value: Option<String>,
    },
}

/// A command for one of the plugin's entities. `toggle` is resolved by the host from the
/// current state, so plugins only see on and off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    TurnOn {
        /// 0–255.
        #[serde(default)]
        brightness: Option<u8>,
        #[serde(default)]
        color_temp_kelvin: Option<u32>,
        /// Seconds.
        #[serde(default)]
        transition: Option<f32>,
    },
    TurnOff {
        #[serde(default)]
        transition: Option<f32>,
    },
    /// For selects: one of the entity's options, already checked by the host.
    SelectOption { option: String },
    /// For notifiers: a message to deliver. `data` holds extras such as `priority`.
    SendMessage {
        message: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        data: crate::Json,
    },
}
