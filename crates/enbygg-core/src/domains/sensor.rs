//! `sensor` and `binary_sensor`: read-only entities.

use crate::entity::{EntityHandle, EntityInfo};
use crate::entity_id::InvalidEntityId;
use crate::hass::Hass;
use crate::state::{Attributes, STATE_OFF, STATE_ON, STATE_UNAVAILABLE, STATE_UNKNOWN};

pub const DOMAIN: &str = "sensor";
pub const BINARY_DOMAIN: &str = "binary_sensor";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateClass {
    Measurement,
    Total,
    TotalIncreasing,
}

impl StateClass {
    pub fn as_str(self) -> &'static str {
        match self {
            StateClass::Measurement => "measurement",
            StateClass::Total => "total",
            StateClass::TotalIncreasing => "total_increasing",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SensorSpec {
    pub unit_of_measurement: Option<String>,
    pub state_class: Option<StateClass>,
    /// Decimals to format numbers with; `None` formats them as given.
    pub precision: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SensorValue {
    Number(f64),
    Text(String),
    Unknown,
    Unavailable,
}

impl SensorValue {
    fn render(&self, precision: Option<usize>) -> String {
        match self {
            SensorValue::Number(n) if !n.is_finite() => STATE_UNKNOWN.into(),
            SensorValue::Number(n) => match precision {
                Some(p) => format!("{n:.p$}"),
                None => n.to_string(),
            },
            SensorValue::Text(t) => t.clone(),
            SensorValue::Unknown => STATE_UNKNOWN.into(),
            SensorValue::Unavailable => STATE_UNAVAILABLE.into(),
        }
    }
}

#[derive(Clone)]
pub struct SensorHandle {
    entity: EntityHandle,
    spec: SensorSpec,
}

impl SensorHandle {
    pub fn entity(&self) -> &EntityHandle {
        &self.entity
    }

    pub fn set(&self, value: SensorValue) {
        let mut a = Attributes::new();
        if let Some(sc) = self.spec.state_class {
            a.insert("state_class".into(), sc.as_str().into());
        }
        if let Some(u) = &self.spec.unit_of_measurement {
            a.insert("unit_of_measurement".into(), u.clone().into());
        }
        self.entity.write(&value.render(self.spec.precision), a);
    }
}

pub fn add(
    hass: &Hass,
    info: EntityInfo,
    spec: SensorSpec,
) -> Result<SensorHandle, InvalidEntityId> {
    hass.mark_loaded(DOMAIN);
    Ok(SensorHandle {
        entity: EntityHandle::register(hass, DOMAIN, info)?,
        spec,
    })
}

#[derive(Clone)]
pub struct BinarySensorHandle {
    entity: EntityHandle,
}

impl BinarySensorHandle {
    pub fn entity(&self) -> &EntityHandle {
        &self.entity
    }

    /// `None` is HA's `unknown`.
    pub fn set(&self, is_on: Option<bool>) {
        let state = match is_on {
            Some(true) => STATE_ON,
            Some(false) => STATE_OFF,
            None => STATE_UNKNOWN,
        };
        self.entity.write(state, Attributes::new());
    }
}

pub fn add_binary(hass: &Hass, info: EntityInfo) -> Result<BinarySensorHandle, InvalidEntityId> {
    hass.mark_loaded(BINARY_DOMAIN);
    Ok(BinarySensorHandle {
        entity: EntityHandle::register(hass, BINARY_DOMAIN, info)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CoreConfig;
    use serde_json::json;

    #[test]
    fn sensor_state_and_attributes() {
        let hass = Hass::new(CoreConfig::default());
        let s = add(
            &hass,
            EntityInfo::new("test", "t1")
                .name("Outdoor Temperature")
                .device_class("temperature"),
            SensorSpec {
                unit_of_measurement: Some("°C".into()),
                state_class: Some(StateClass::Measurement),
                precision: Some(1),
            },
        )
        .unwrap();
        s.set(SensorValue::Number(21.04));
        let st = hass.states().get("sensor.outdoor_temperature").unwrap();
        assert_eq!(st.state, "21.0");
        assert_eq!(
            serde_json::Value::Object((*st.attributes).clone()),
            json!({
                "state_class": "measurement", "unit_of_measurement": "°C",
                "device_class": "temperature", "friendly_name": "Outdoor Temperature",
            })
        );
        s.set(SensorValue::Number(f64::NAN));
        assert_eq!(
            hass.states()
                .get("sensor.outdoor_temperature")
                .unwrap()
                .state,
            "unknown"
        );
    }
}
