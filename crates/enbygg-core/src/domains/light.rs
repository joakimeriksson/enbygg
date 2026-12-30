//! `light`: typed state, typed commands, and the HA services that route to [`Light`] entities.

use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::entity::{EntityComponent, EntityHandle, EntityInfo};
use crate::entity_id::InvalidEntityId;
use crate::hass::Hass;
use crate::service::{
    ServiceCall, ServiceData, ServiceError, ServiceResult, SupportsResponse, handler,
};
use crate::state::{Attributes, STATE_OFF, STATE_ON, STATE_UNKNOWN};

pub const DOMAIN: &str = "light";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColorMode {
    OnOff,
    Brightness,
    ColorTemp,
}

impl ColorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ColorMode::OnOff => "onoff",
            ColorMode::Brightness => "brightness",
            ColorMode::ColorTemp => "color_temp",
        }
    }

    fn has_brightness(self) -> bool {
        self != ColorMode::OnOff
    }
}

/// What a light can do; fixed for the entity's lifetime.
#[derive(Debug, Clone, PartialEq)]
pub struct LightFeatures {
    pub supported_color_modes: Vec<ColorMode>,
    pub min_color_temp_kelvin: u32,
    pub max_color_temp_kelvin: u32,
    /// HA's `LightEntityFeature` bits (effect 4, flash 8, transition 32).
    pub supported_features: u32,
}

impl LightFeatures {
    pub fn onoff() -> Self {
        Self {
            supported_color_modes: vec![ColorMode::OnOff],
            min_color_temp_kelvin: 2000,
            max_color_temp_kelvin: 6500,
            supported_features: 0,
        }
    }

    pub fn brightness() -> Self {
        Self {
            supported_color_modes: vec![ColorMode::Brightness],
            ..Self::onoff()
        }
    }

    pub fn color_temp(min_kelvin: u32, max_kelvin: u32) -> Self {
        Self {
            supported_color_modes: vec![ColorMode::ColorTemp],
            min_color_temp_kelvin: min_kelvin,
            max_color_temp_kelvin: max_kelvin,
            supported_features: 0,
        }
    }

    pub fn supports(&self, mode: ColorMode) -> bool {
        self.supported_color_modes.contains(&mode)
    }

    pub fn supports_brightness(&self) -> bool {
        self.supported_color_modes
            .iter()
            .any(|m| m.has_brightness())
    }

    /// The mode a light is in when the integration does not say.
    fn default_mode(&self) -> ColorMode {
        self.supported_color_modes
            .iter()
            .copied()
            .max()
            .unwrap_or(ColorMode::OnOff)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LightState {
    /// `None` is HA's `unknown`.
    pub is_on: Option<bool>,
    pub brightness: Option<u8>,
    pub color_mode: Option<ColorMode>,
    pub color_temp_kelvin: Option<u32>,
}

impl LightState {
    /// HA's state string and attributes, in HA's attribute order.
    pub fn to_ha(&self, f: &LightFeatures) -> (&'static str, Attributes) {
        let on = self.is_on == Some(true);
        let mode = self.color_mode.unwrap_or_else(|| f.default_mode());
        let mut a = Attributes::new();
        if f.supports(ColorMode::ColorTemp) {
            a.insert(
                "min_color_temp_kelvin".into(),
                f.min_color_temp_kelvin.into(),
            );
            a.insert(
                "max_color_temp_kelvin".into(),
                f.max_color_temp_kelvin.into(),
            );
        }
        let modes: Vec<Value> = f
            .supported_color_modes
            .iter()
            .map(|m| m.as_str().into())
            .collect();
        a.insert("supported_color_modes".into(), modes.into());
        a.insert(
            "color_mode".into(),
            if on {
                mode.as_str().into()
            } else {
                Value::Null
            },
        );
        if f.supports_brightness() {
            a.insert(
                "brightness".into(),
                match self.brightness {
                    Some(b) if on => b.into(),
                    _ => Value::Null,
                },
            );
        }
        if f.supports(ColorMode::ColorTemp) {
            a.insert(
                "color_temp_kelvin".into(),
                match self.color_temp_kelvin {
                    Some(k) if on && mode == ColorMode::ColorTemp => k.into(),
                    _ => Value::Null,
                },
            );
        }
        a.insert("supported_features".into(), f.supported_features.into());
        let state = match self.is_on {
            Some(true) => STATE_ON,
            Some(false) => STATE_OFF,
            None => STATE_UNKNOWN,
        };
        (state, a)
    }
}

/// `light.turn_on` parameters, validated.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnOn {
    pub brightness: Option<u8>,
    pub color_temp_kelvin: Option<u32>,
    pub transition: Option<f32>,
}

fn number(data: &ServiceData, key: &str) -> Result<Option<f64>, ServiceError> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .filter(|n: &f64| n.is_finite())
            .map(Some)
            .ok_or_else(|| ServiceError::Invalid(format!("expected a number for {key}"))),
    }
}

fn in_range(key: &str, v: f64, min: f64, max: f64) -> Result<f64, ServiceError> {
    if (min..=max).contains(&v) {
        Ok(v)
    } else {
        Err(ServiceError::Invalid(format!(
            "value must be between {min} and {max} for dictionary value @ data['{key}']"
        )))
    }
}

impl TurnOn {
    /// Parse service data. `current_brightness` resolves `brightness_step(_pct)`.
    pub fn parse(
        data: &ServiceData,
        features: &LightFeatures,
        current_brightness: Option<u8>,
    ) -> Result<Self, ServiceError> {
        let mut brightness = match (number(data, "brightness")?, number(data, "brightness_pct")?) {
            (Some(b), _) => Some(in_range("brightness", b, 0.0, 255.0)?),
            (None, Some(p)) => Some(in_range("brightness_pct", p, 0.0, 100.0)? * 255.0 / 100.0),
            (None, None) => None,
        };
        let step = match (
            number(data, "brightness_step")?,
            number(data, "brightness_step_pct")?,
        ) {
            (Some(s), _) => Some(in_range("brightness_step", s, -255.0, 255.0)?),
            (None, Some(p)) => {
                Some(in_range("brightness_step_pct", p, -100.0, 100.0)? * 255.0 / 100.0)
            }
            (None, None) => None,
        };
        if let Some(s) = step {
            let base = f64::from(current_brightness.unwrap_or(0));
            brightness = Some((base + s).clamp(0.0, 255.0));
        }
        let kelvin = number(data, "color_temp_kelvin")?.or(number(data, "kelvin")?);
        let color_temp_kelvin = kelvin.map(|k| {
            (k.round() as u32).clamp(
                features.min_color_temp_kelvin,
                features.max_color_temp_kelvin,
            )
        });
        let transition = number(data, "transition")?
            .map(|t| in_range("transition", t, 0.0, 6553.0))
            .transpose()?
            .map(|t| t as f32);
        Ok(Self {
            brightness: brightness.map(|b| b.round() as u8),
            color_temp_kelvin,
            transition,
        })
    }
}

/// What a light integration implements.
#[async_trait]
pub trait Light: Send + Sync + 'static {
    async fn turn_on(&self, params: TurnOn) -> Result<(), ServiceError>;
    async fn turn_off(&self, transition: Option<f32>) -> Result<(), ServiceError>;
}

type Component = EntityComponent<dyn Light>;

/// Per-light data the component keeps next to the trait object.
#[derive(Default)]
struct Features(Mutex<std::collections::HashMap<String, LightFeatures>>);

/// Publishes a light's state.
#[derive(Clone)]
pub struct LightHandle {
    entity: EntityHandle,
    features: Arc<LightFeatures>,
}

impl LightHandle {
    pub fn entity(&self) -> &EntityHandle {
        &self.entity
    }

    pub fn features(&self) -> &LightFeatures {
        &self.features
    }

    pub fn update(&self, state: &LightState) {
        let (s, a) = state.to_ha(&self.features);
        self.entity.write(s, a);
    }
}

/// Add a light. `make` builds the integration's object from its handle, so the object can
/// publish state from the start.
pub fn add<L: Light>(
    hass: &Hass,
    info: EntityInfo,
    features: LightFeatures,
    make: impl FnOnce(LightHandle) -> Arc<L>,
) -> Result<Arc<L>, InvalidEntityId> {
    setup(hass);
    let entity = EntityHandle::register(hass, DOMAIN, info)?;
    let handle = LightHandle {
        entity: entity.clone(),
        features: Arc::new(features.clone()),
    };
    let light = make(handle);
    hass.extension::<Features>()
        .0
        .lock()
        .insert(entity.entity_id().to_string(), features);
    hass.extension::<Component>()
        .insert(entity, light.clone() as Arc<dyn Light>);
    Ok(light)
}

/// Forget an entity added with [`add`] (its state and registry entry go with
/// [`EntityHandle::remove`]).
pub fn remove(hass: &Hass, entity_id: &str) -> bool {
    hass.extension::<Features>().0.lock().remove(entity_id);
    hass.extension::<Component>().remove(entity_id)
}

/// Register the light services (once).
pub fn setup(hass: &Hass) {
    if hass.is_loaded(DOMAIN) {
        return;
    }
    for service in ["turn_on", "turn_off", "toggle"] {
        let h = hass.clone();
        hass.register_service(
            DOMAIN,
            service,
            description(service),
            SupportsResponse::None,
            handler(move |call| {
                let h = h.clone();
                async move { handle_call(&h, call).await }
            }),
        );
    }
    let h = hass.clone();
    hass.on_entity_renamed(move |old, new| {
        h.extension::<Component>().rename(old, new);
        let features = h.extension::<Features>();
        let mut f = features.0.lock();
        if let Some(v) = f.remove(old) {
            f.insert(new.to_string(), v);
        }
    });
    hass.mark_loaded(DOMAIN);
}

async fn handle_call(hass: &Hass, call: ServiceCall) -> ServiceResult {
    let component = hass.extension::<Component>();
    let features = hass.extension::<Features>();
    for (light, handle) in component.resolve(&call.data) {
        let entity_id = handle.entity_id();
        let id = entity_id.as_str();
        let current = hass.states().get(id);
        let f = features
            .0
            .lock()
            .get(id)
            .cloned()
            .unwrap_or_else(LightFeatures::onoff);
        let on = match &*call.service {
            "turn_on" => true,
            "turn_off" => false,
            _ => !current.as_ref().is_some_and(|s| s.is_on()),
        };
        handle.set_context(call.context.clone());
        if on {
            let current_brightness = current
                .as_ref()
                .and_then(|s| s.attributes.get("brightness"))
                .and_then(Value::as_u64)
                .and_then(|b| u8::try_from(b).ok());
            let params = TurnOn::parse(&call.data, &f, current_brightness)?;
            // HA: turning on with brightness 0 turns the light off.
            if params.brightness == Some(0) {
                light.turn_off(params.transition).await?;
            } else {
                light.turn_on(params).await?;
            }
        } else {
            let transition = number(&call.data, "transition")?.map(|t| t as f32);
            light.turn_off(transition).await?;
        }
    }
    Ok(None)
}

fn description(service: &str) -> Value {
    let target = json!({"entity": [{"domain": ["light"]}]});
    let transition =
        json!({"selector": {"number": {"min": 0, "max": 300, "unit_of_measurement": "seconds"}}});
    match service {
        "turn_off" => json!({"fields": {"transition": transition}, "target": target}),
        _ => json!({
            "fields": {
                "transition": transition,
                "brightness": {"selector": {"number": {"min": 0, "max": 255}}},
                "brightness_pct": {"selector": {"number": {"min": 0, "max": 100, "unit_of_measurement": "%"}}},
                "brightness_step_pct": {"selector": {"number": {"min": -100, "max": 100, "unit_of_measurement": "%"}}},
                "color_temp_kelvin": {"selector": {"color_temp": {"unit": "kelvin", "min": 2000, "max": 6500}}},
            },
            "target": target,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(v: Value) -> ServiceData {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn parses_turn_on() {
        let f = LightFeatures::color_temp(2200, 6000);
        let p = TurnOn::parse(
            &data(json!({"brightness_pct": 50, "color_temp_kelvin": 9000})),
            &f,
            None,
        )
        .unwrap();
        assert_eq!(p.brightness, Some(128));
        assert_eq!(p.color_temp_kelvin, Some(6000));
        assert!(TurnOn::parse(&data(json!({"brightness": 300})), &f, None).is_err());
        assert!(TurnOn::parse(&data(json!({"brightness": "x"})), &f, None).is_err());
        let p = TurnOn::parse(&data(json!({"brightness_step": -50})), &f, Some(30)).unwrap();
        assert_eq!(p.brightness, Some(0));
    }

    #[test]
    fn ha_attributes() {
        let f = LightFeatures::color_temp(2000, 6500);
        let on = LightState {
            is_on: Some(true),
            brightness: Some(200),
            color_mode: None,
            color_temp_kelvin: Some(3000),
        };
        let (s, a) = on.to_ha(&f);
        assert_eq!(s, "on");
        assert_eq!(
            Value::Object(a),
            json!({
                "min_color_temp_kelvin": 2000, "max_color_temp_kelvin": 6500,
                "supported_color_modes": ["color_temp"], "color_mode": "color_temp",
                "brightness": 200, "color_temp_kelvin": 3000, "supported_features": 0,
            })
        );
        let off = LightState {
            is_on: Some(false),
            ..on
        };
        let (s, a) = off.to_ha(&f);
        assert_eq!(s, "off");
        assert_eq!(a["color_mode"], Value::Null);
        assert_eq!(a["brightness"], Value::Null);
        let (s, a) = LightState::default().to_ha(&LightFeatures::onoff());
        assert_eq!(s, "unknown");
        assert!(a.get("brightness").is_none());
    }
}
