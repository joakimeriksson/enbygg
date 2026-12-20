//! Typed entity domains (docs/design.md §4, "Typed domains").

pub mod homeassistant;
pub mod light;
pub mod notify;
pub mod select;
pub mod sensor;
pub mod sun;
pub mod switch;

use crate::hass::Hass;

/// Register the services of every built-in domain.
pub fn setup(hass: &Hass) {
    homeassistant::setup(hass);
    light::setup(hass);
    switch::setup(hass);
    select::setup(hass);
}
