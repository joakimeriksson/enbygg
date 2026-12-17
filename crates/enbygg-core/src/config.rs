//! Core configuration: location, units, language (HA's `homeassistant:` section).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UnitSystem {
    #[default]
    Metric,
    UsCustomary,
}

impl UnitSystem {
    /// `UnitSystem.as_dict()`.
    pub fn to_json(self) -> Value {
        match self {
            UnitSystem::Metric => json!({
                "length": "km", "accumulated_precipitation": "mm", "area": "m²", "mass": "g",
                "pressure": "Pa", "temperature": "°C", "volume": "L", "wind_speed": "m/s",
            }),
            UnitSystem::UsCustomary => json!({
                "length": "mi", "accumulated_precipitation": "in", "area": "ft²", "mass": "lb",
                "pressure": "psi", "temperature": "°F", "volume": "gal", "wind_speed": "mph",
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoreConfig {
    pub location_name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub elevation: i32,
    /// IANA name, e.g. `Europe/Stockholm`.
    pub time_zone: String,
    pub unit_system: UnitSystem,
    pub currency: String,
    pub country: Option<String>,
    pub language: String,
    /// Radius of the home zone, in metres.
    pub radius: u32,
    pub external_url: Option<String>,
    pub internal_url: Option<String>,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            location_name: "Home".into(),
            latitude: 0.0,
            longitude: 0.0,
            elevation: 0,
            time_zone: "UTC".into(),
            unit_system: UnitSystem::Metric,
            currency: "EUR".into(),
            country: None,
            language: "en".into(),
            radius: 100,
            external_url: None,
            internal_url: None,
        }
    }
}
