//! `sun.sun`: whether the sun is above the horizon at the configured location, with the next
//! rising and setting, as HA's `sun` integration provides. Computed locally (NOAA's
//! approximation, accurate to about a minute), no network needed.

use std::f64::consts::PI;

use serde_json::{Map, json};

use crate::entity::{EntityHandle, EntityInfo};
use crate::hass::Hass;
use crate::time::Timestamp;

/// The sun's centre at this elevation (degrees) is sunrise/sunset: refraction plus its radius.
const HORIZON: f64 = -0.833;

fn rad(d: f64) -> f64 {
    d * PI / 180.0
}

fn deg(r: f64) -> f64 {
    r * 180.0 / PI
}

/// Solar elevation and azimuth in degrees at `t` (seconds since the Unix epoch, UTC).
pub fn position(t: f64, lat: f64, lon: f64) -> (f64, f64) {
    let n = t / 86_400.0 + 2_440_587.5 - 2_451_545.0;
    let l = (280.460 + 0.985_647_4 * n).rem_euclid(360.0);
    let g = rad((357.528 + 0.985_600_3 * n).rem_euclid(360.0));
    let lambda = rad(l + 1.915 * g.sin() + 0.020 * (2.0 * g).sin());
    let eps = rad(23.439 - 0.000_000_4 * n);
    let ra = (eps.cos() * lambda.sin()).atan2(lambda.cos());
    let dec = (eps.sin() * lambda.sin()).asin();
    let gmst = (18.697_374_558 + 24.065_709_824_419_08 * n).rem_euclid(24.0);
    let h = rad((gmst * 15.0 + lon - deg(ra)).rem_euclid(360.0));
    let lat = rad(lat);
    let elevation = (lat.sin() * dec.sin() + lat.cos() * dec.cos() * h.cos()).asin();
    let azimuth = (-h.sin()).atan2(dec.tan() * lat.cos() - lat.sin() * h.cos());
    (deg(elevation), deg(azimuth).rem_euclid(360.0))
}

/// The next time after `t` the sun crosses the horizon upwards (`rising`) or downwards,
/// within two days. `None` in polar day or night.
pub fn next_crossing(t: f64, lat: f64, lon: f64, rising: bool) -> Option<f64> {
    let above = |x: f64| position(x, lat, lon).0 > HORIZON;
    let step = 600.0;
    let mut a = t;
    let mut was = above(a);
    while a < t + 2.0 * 86_400.0 {
        let b = a + step;
        let now = above(b);
        if now != was && now == rising {
            // Bisect to one second.
            let (mut lo, mut hi) = (a, b);
            while hi - lo > 1.0 {
                let mid = (lo + hi) / 2.0;
                if above(mid) == rising {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            return Some(hi.round());
        }
        was = now;
        a = b;
    }
    None
}

fn iso(secs: Option<f64>) -> serde_json::Value {
    match secs {
        Some(s) => json!(Timestamp::from_micros((s * 1e6) as i64).to_iso()),
        None => serde_json::Value::Null,
    }
}

/// Register `sun.sun` and keep it current: updated every minute and exactly at sunrise and
/// sunset.
pub fn setup(hass: &Hass) {
    let config = hass.config();
    let (lat, lon) = (config.latitude, config.longitude);
    let handle = match EntityHandle::register(
        hass,
        "sun",
        EntityInfo {
            platform: "sun".into(),
            unique_id: None,
            name: Some("Sun".into()),
            ..Default::default()
        },
    ) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("sun: {e}");
            return;
        }
    };
    hass.mark_loaded("sun");
    tokio::spawn(async move {
        loop {
            let now = Timestamp::now().as_micros() as f64 / 1e6;
            let (elevation, azimuth) = position(now, lat, lon);
            let up = elevation > HORIZON;
            let rising = next_crossing(now, lat, lon, true);
            let setting = next_crossing(now, lat, lon, false);
            let mut attrs = Map::new();
            attrs.insert("next_rising".into(), iso(rising));
            attrs.insert("next_setting".into(), iso(setting));
            attrs.insert(
                "elevation".into(),
                json!((elevation * 100.0).round() / 100.0),
            );
            attrs.insert("azimuth".into(), json!((azimuth * 100.0).round() / 100.0));
            attrs.insert(
                "rising".into(),
                json!(position(now + 60.0, lat, lon).0 > elevation),
            );
            handle.write(if up { "above_horizon" } else { "below_horizon" }, attrs);
            // Wake at the next crossing (if sooner than a minute) to switch state on time.
            let next = [rising, setting]
                .into_iter()
                .flatten()
                .map(|t| t - now)
                .fold(60.0, f64::min)
                .max(1.0);
            tokio::time::sleep(std::time::Duration::from_secs_f64(next)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stockholm_midsummer_and_midwinter() {
        // 2026-06-21 12:00 UTC (14:00 local): high sun in Stockholm.
        let t = 1_782_043_200.0;
        let (el, _) = position(t, 59.33, 18.07);
        assert!((50.0..56.0).contains(&el), "{el}");
        // Sunset that evening is around 20:08 UTC (22:08 local).
        let set = next_crossing(t, 59.33, 18.07, false).unwrap();
        let hours = (set - t) / 3600.0;
        assert!((7.9..8.4).contains(&hours), "{hours}");
        // Midwinter midnight UTC: below the horizon.
        let (el, _) = position(1_797_811_200.0, 59.33, 18.07);
        assert!(el < -30.0, "{el}");
    }

    #[test]
    fn polar_night_has_no_rising() {
        // Svalbard, 2026-12-21: the sun does not rise.
        assert_eq!(next_crossing(1_797_811_200.0, 78.2, 15.6, true), None);
    }
}
