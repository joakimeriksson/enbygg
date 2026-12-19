//! Fill a history folder with a week of made-up readings, to try the graphs.
//!
//! ```text
//! cargo run --release -p enbygg-history --example seed_demo -- /path/to/config [days]
//! ```
//!
//! Writes into `<config>/history`: indoor and outdoor temperature every minute, power every
//! 10 s, an energy meter, a light and a door. Start enbygg with `--config /path/to/config`
//! and open the Graphs panel.

use std::path::PathBuf;
use std::sync::Arc;

use enbygg_core::{Context, EntityId, State, Timestamp};
use enbygg_history::{History, HistoryConfig};
use serde_json::{Value, json};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn state(entity: &str, value: String, ts: i64, attrs: &Value) -> State {
    let t = Timestamp::from_micros(ts * 1000);
    State {
        entity_id: EntityId::parse(entity).expect("entity id"),
        state: value,
        attributes: Arc::new(attrs.as_object().cloned().unwrap_or_default()),
        last_changed: t,
        last_updated: t,
        last_reported: t,
        context: Context::default(),
    }
}

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let config = PathBuf::from(args.next().expect("usage: seed_demo <config dir> [days]"));
    let days: i64 = args.next().and_then(|d| d.parse().ok()).unwrap_or(7);
    let now = Timestamp::now().as_millis();
    let start = now - days * 86_400_000;
    let h = History::open_at(&config.join("history"), HistoryConfig::default(), start)?;

    let indoor = json!({"unit_of_measurement": "°C", "device_class": "temperature", "state_class": "measurement", "friendly_name": "Living room temperature"});
    let outdoor = json!({"unit_of_measurement": "°C", "device_class": "temperature", "state_class": "measurement", "friendly_name": "Outdoor temperature"});
    let power = json!({"unit_of_measurement": "W", "device_class": "power", "state_class": "measurement", "friendly_name": "House power"});
    let energy = json!({"unit_of_measurement": "kWh", "device_class": "energy", "state_class": "total_increasing", "friendly_name": "House energy"});
    let light = json!({"friendly_name": "Hallway light"});
    let door = json!({"device_class": "door", "friendly_name": "Front door"});

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut kwh, mut light_on, mut door_open) = (12_345.0_f64, false, false);
    let mut t = start;
    let mut last_flush = start;
    let day = |t: i64| ((t % 86_400_000) as f64 / 86_400_000.0) * std::f64::consts::TAU;
    while t < now {
        // Power every 10 s: a base load, a daytime hump and a kettle now and then.
        let d = day(t);
        let mut w = 380.0 + 600.0 * (0.5 - 0.5 * (d - 0.6).cos()).powi(2) + 40.0 * rng.next();
        if rng.next() < 0.002 {
            w += 2000.0;
        }
        h.record(&state("sensor.house_power", format!("{w:.0}"), t, &power));
        kwh += w * 10.0 / 3_600_000.0;
        if t % 60_000 < 10_000 {
            let inside = 21.0 + 0.8 * (d - 2.0).sin() + 0.15 * rng.next();
            let outside = 2.0 + 4.0 * (d - 2.3).sin() + 0.5 * rng.next()
                - (t - start) as f64 / 86_400_000.0 * 0.4;
            h.record(&state(
                "sensor.living_room_temperature",
                format!("{inside:.1}"),
                t,
                &indoor,
            ));
            h.record(&state(
                "sensor.outdoor_temperature",
                format!("{outside:.1}"),
                t,
                &outdoor,
            ));
            h.record(&state(
                "sensor.house_energy",
                format!("{kwh:.3}"),
                t,
                &energy,
            ));
            // The light: evenings, and the door now and then.
            let hour = (t % 86_400_000) / 3_600_000;
            let want = (16..23).contains(&hour) && rng.next() > 0.02;
            if want != light_on {
                light_on = want;
                h.record(&state(
                    "light.hallway",
                    if want { "on" } else { "off" }.into(),
                    t,
                    &light,
                ));
            }
            if door_open || rng.next() < 0.004 {
                door_open = !door_open;
                h.record(&state(
                    "binary_sensor.front_door",
                    if door_open { "on" } else { "off" }.into(),
                    t,
                    &door,
                ));
            }
        }
        t += 10_000;
        if t - last_flush >= 3_600_000 {
            h.flush_at(t);
            h.maintain(t);
            last_flush = t;
        }
    }
    h.flush_at(now);
    h.maintain(now);
    let used: u64 = h.usage().tiers.iter().map(|t| t.bytes).sum();
    println!(
        "wrote {days} days into {} ({} kB)",
        config.join("history").display(),
        used / 1024
    );
    Ok(())
}
