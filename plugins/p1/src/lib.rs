//! Electricity meters with a P1 or HAN port, read over TCP ("telnet").
//!
//! Most P1/HAN readers (ser2net bridges, ESP-based P1 dongles, many smart-meter gateways)
//! re-send the meter's DSMR telegrams on a TCP port. Configure one with:
//!
//! ```toml
//! [[plugin]]
//! use = "p1"
//! host = "192.168.1.60"
//! port = 23          # default
//! # name = "Meter"   # optional prefix for entity names
//! ```
//!
//! Sensors appear on the first telegram, one per value the meter sends: energy import and
//! export (total and per tariff), power import, export and net, per-phase power, voltage and
//! current, gas or water from M-Bus sub-meters, tariff and power-failure counts. Energy
//! sensors are `total_increasing`, so they work in HA's energy dashboard.
//!
//! Telegrams that fail their CRC are dropped. If the reader goes quiet for a minute, the plugin
//! reconnects; a lost connection makes the sensors `unavailable` and is retried with backoff.

pub mod dsmr;

use std::collections::BTreeSet;

use enbygg_plugin::entity::{self, DeviceDesc, EntityDesc, StateClass};
use enbygg_plugin::{Ctx, Event, Manifest, Plugin, config_str};

use dsmr::{Crc, Line, Reader, Telegram};

const CONN: u32 = 1;
const T_RECONNECT: u32 = 1;
const T_WATCHDOG: u32 = 2;
const WATCHDOG_MS: u64 = 15_000;
/// Meters send every 1 s (DSMR 5) or 10 s (older): a minute of silence means a stuck reader.
const SILENCE_MS: i64 = 60_000;
const MAX_BACKOFF_MS: u64 = 60_000;
const DEFAULT_PORT: u16 = 23;

/// A value the meter sends, and the sensor it becomes.
struct Def {
    obis: &'static str,
    key: &'static str,
    name: &'static str,
    class: Option<&'static str>,
    state_class: StateClass,
    precision: u8,
}

const fn def(
    obis: &'static str,
    key: &'static str,
    name: &'static str,
    class: Option<&'static str>,
    state_class: StateClass,
    precision: u8,
) -> Def {
    Def {
        obis,
        key,
        name,
        class,
        state_class,
        precision,
    }
}

use StateClass::{Measurement as M, TotalIncreasing as T};

const ENERGY: Option<&str> = Some("energy");
const POWER: Option<&str> = Some("power");
const VOLTAGE: Option<&str> = Some("voltage");
const CURRENT: Option<&str> = Some("current");
const RPOWER: Option<&str> = Some("reactive_power");

const DEFS: &[Def] = &[
    def("1-0:1.8.0", "energy_import", "Energy import", ENERGY, T, 3),
    def("1-0:2.8.0", "energy_export", "Energy export", ENERGY, T, 3),
    def(
        "1-0:1.8.1",
        "energy_import_t1",
        "Energy import tariff 1",
        ENERGY,
        T,
        3,
    ),
    def(
        "1-0:1.8.2",
        "energy_import_t2",
        "Energy import tariff 2",
        ENERGY,
        T,
        3,
    ),
    def(
        "1-0:2.8.1",
        "energy_export_t1",
        "Energy export tariff 1",
        ENERGY,
        T,
        3,
    ),
    def(
        "1-0:2.8.2",
        "energy_export_t2",
        "Energy export tariff 2",
        ENERGY,
        T,
        3,
    ),
    def(
        "1-0:3.8.0",
        "reactive_energy_import",
        "Reactive energy import",
        None,
        T,
        3,
    ),
    def(
        "1-0:4.8.0",
        "reactive_energy_export",
        "Reactive energy export",
        None,
        T,
        3,
    ),
    def("1-0:1.7.0", "power_import", "Power import", POWER, M, 3),
    def("1-0:2.7.0", "power_export", "Power export", POWER, M, 3),
    def(
        "1-0:3.7.0",
        "reactive_power_import",
        "Reactive power import",
        RPOWER,
        M,
        3,
    ),
    def(
        "1-0:4.7.0",
        "reactive_power_export",
        "Reactive power export",
        RPOWER,
        M,
        3,
    ),
    def(
        "1-0:21.7.0",
        "power_import_l1",
        "Power import L1",
        POWER,
        M,
        3,
    ),
    def(
        "1-0:41.7.0",
        "power_import_l2",
        "Power import L2",
        POWER,
        M,
        3,
    ),
    def(
        "1-0:61.7.0",
        "power_import_l3",
        "Power import L3",
        POWER,
        M,
        3,
    ),
    def(
        "1-0:22.7.0",
        "power_export_l1",
        "Power export L1",
        POWER,
        M,
        3,
    ),
    def(
        "1-0:42.7.0",
        "power_export_l2",
        "Power export L2",
        POWER,
        M,
        3,
    ),
    def(
        "1-0:62.7.0",
        "power_export_l3",
        "Power export L3",
        POWER,
        M,
        3,
    ),
    def(
        "1-0:23.7.0",
        "reactive_power_import_l1",
        "Reactive power import L1",
        RPOWER,
        M,
        3,
    ),
    def(
        "1-0:43.7.0",
        "reactive_power_import_l2",
        "Reactive power import L2",
        RPOWER,
        M,
        3,
    ),
    def(
        "1-0:63.7.0",
        "reactive_power_import_l3",
        "Reactive power import L3",
        RPOWER,
        M,
        3,
    ),
    def(
        "1-0:24.7.0",
        "reactive_power_export_l1",
        "Reactive power export L1",
        RPOWER,
        M,
        3,
    ),
    def(
        "1-0:44.7.0",
        "reactive_power_export_l2",
        "Reactive power export L2",
        RPOWER,
        M,
        3,
    ),
    def(
        "1-0:64.7.0",
        "reactive_power_export_l3",
        "Reactive power export L3",
        RPOWER,
        M,
        3,
    ),
    def("1-0:32.7.0", "voltage_l1", "Voltage L1", VOLTAGE, M, 1),
    def("1-0:52.7.0", "voltage_l2", "Voltage L2", VOLTAGE, M, 1),
    def("1-0:72.7.0", "voltage_l3", "Voltage L3", VOLTAGE, M, 1),
    def("1-0:31.7.0", "current_l1", "Current L1", CURRENT, M, 1),
    def("1-0:51.7.0", "current_l2", "Current L2", CURRENT, M, 1),
    def("1-0:71.7.0", "current_l3", "Current L3", CURRENT, M, 1),
    def(
        "0-0:96.7.21",
        "power_failures",
        "Power failures",
        None,
        T,
        0,
    ),
    def(
        "0-0:96.7.9",
        "long_power_failures",
        "Long power failures",
        None,
        T,
        0,
    ),
    def(
        "1-0:32.32.0",
        "voltage_sags_l1",
        "Voltage sags L1",
        None,
        T,
        0,
    ),
    def(
        "1-0:52.32.0",
        "voltage_sags_l2",
        "Voltage sags L2",
        None,
        T,
        0,
    ),
    def(
        "1-0:72.32.0",
        "voltage_sags_l3",
        "Voltage sags L3",
        None,
        T,
        0,
    ),
    def(
        "1-0:32.36.0",
        "voltage_swells_l1",
        "Voltage swells L1",
        None,
        T,
        0,
    ),
    def(
        "1-0:52.36.0",
        "voltage_swells_l2",
        "Voltage swells L2",
        None,
        T,
        0,
    ),
    def(
        "1-0:72.36.0",
        "voltage_swells_l3",
        "Voltage swells L3",
        None,
        T,
        0,
    ),
];

/// The maker behind a DSMR/IEC 62056-21 flag id (the first three letters of the header).
fn manufacturer(code: &str) -> &str {
    match code.to_ascii_uppercase().as_str() {
        "ISK" => "Iskraemeco",
        "KFM" => "Kaifa",
        "ELL" | "ELS" => "Elster",
        "LGF" | "LGZ" => "Landis+Gyr",
        "KAM" => "Kamstrup",
        "AUX" => "Ningbo Sanxing",
        "SAG" | "EST" => "Sagemcom",
        "XMX" => "Xemex",
        "ADN" | "AIE" => "Aidon",
        "ZTE" => "ZTE",
        "FLU" => "Fluvius",
        _ => code,
    }
}

/// HA's spelling of the units meters send.
fn unit(u: &str) -> String {
    match u {
        "m3" => "m³".into(),
        "kVArh" | "kvarh" => "kvarh".into(),
        "kVAr" | "kvar" => "kvar".into(),
        other => other.into(),
    }
}

#[derive(Default)]
pub struct P1 {
    host: String,
    port: u16,
    prefix: String,
    reader: Reader,
    added: BTreeSet<String>,
    connected: bool,
    stopped: bool,
    backoff_ms: u64,
    last_telegram_ms: i64,
    telegrams: u64,
    bad_crc: u64,
    meter: String,
}

impl Plugin for P1 {
    fn manifest() -> Manifest {
        Manifest::new("p1", "P1/HAN electricity meter", env!("CARGO_PKG_VERSION"))
            .description("DSMR telegrams from a P1 or HAN port, read over TCP")
            .network("{host}:{port}")
            .network("{host}:23")
            .domains(&["sensor"])
            .config("host", true, "the P1 reader's address")
            .config("port", false, "its TCP port (default 23)")
            .config("name", false, "a prefix for the sensor names")
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        if self.stopped {
            return;
        }
        match event {
            Event::Start { config, .. } => {
                let Some(host) = config_str(&config, "host").filter(|h| !h.trim().is_empty())
                else {
                    self.stopped = true;
                    ctx.fail("set `host` to the address of the P1 reader");
                    return;
                };
                self.host = host.trim().to_string();
                self.port = match config.get("port") {
                    None => DEFAULT_PORT,
                    Some(p) => match p.as_u64().and_then(|p| u16::try_from(p).ok()) {
                        Some(p) if p > 0 => p,
                        _ => {
                            self.stopped = true;
                            ctx.fail(format!("`port` must be a TCP port number, not {p}"));
                            return;
                        }
                    },
                };
                self.prefix = config_str(&config, "name").unwrap_or_default();
                self.backoff_ms = 1_000;
                ctx.connect(CONN, &self.host, self.port, None);
                ctx.timer(T_WATCHDOG, WATCHDOG_MS);
            }
            Event::Connected { .. } => {
                self.connected = true;
                self.last_telegram_ms = ctx.now_ms();
                self.reader = Reader::default();
                ctx.info(format!("connected to {}:{}", self.host, self.port));
            }
            Event::Received { data, .. } => {
                self.reader.push(&data);
                while let Some(t) = self.reader.next_telegram() {
                    self.telegram(&t, ctx);
                }
            }
            Event::Closed { error, .. } => {
                let why = error.map_or("closed by the reader".to_string(), |e| e.message);
                self.lost(ctx, &why);
            }
            Event::Timer { id: T_RECONNECT } => {
                ctx.connect(CONN, &self.host, self.port, None);
            }
            Event::Timer { id: T_WATCHDOG } => {
                ctx.timer(T_WATCHDOG, WATCHDOG_MS);
                if self.connected && ctx.now_ms() - self.last_telegram_ms > SILENCE_MS {
                    ctx.close(CONN);
                    self.lost(ctx, "no telegram for a minute");
                }
            }
            _ => {}
        }
    }
}

impl P1 {
    fn lost(&mut self, ctx: &mut Ctx, why: &str) {
        if self.connected || self.backoff_ms == 1_000 {
            ctx.warn(format!("{}:{}: {why}; retrying", self.host, self.port));
        }
        self.connected = false;
        ctx.all_unavailable();
        ctx.timer(T_RECONNECT, self.backoff_ms);
        self.backoff_ms = (self.backoff_ms * 2).min(MAX_BACKOFF_MS);
    }

    /// The meter, from its identification line (`/ISk5\2MT382-1000`: maker `ISk`, model
    /// `MT382-1000`).
    fn device(&self) -> DeviceDesc {
        let mut d = DeviceDesc::new("meter", &self.name("Electricity meter"));
        let header = self.meter.as_str();
        if let Some(code) = header.get(0..3) {
            d.manufacturer = Some(manufacturer(code).to_string());
        }
        let model = header.get(4..).unwrap_or_default();
        let model = model
            .strip_prefix('\\')
            .map_or(model, |m| m.get(1..).unwrap_or_default())
            .trim();
        if !model.is_empty() {
            d.model = Some(model.to_string());
        }
        d
    }

    fn name(&self, name: &str) -> String {
        if self.prefix.trim().is_empty() {
            name.to_string()
        } else {
            format!("{} {name}", self.prefix.trim())
        }
    }

    /// Add the entity `key` the first time it is seen; `desc` runs only then.
    fn ensure(&mut self, ctx: &mut Ctx, key: &str, desc: impl FnOnce(&Self) -> EntityDesc) {
        if self.added.contains(key) {
            return;
        }
        let d = desc(self).device(self.device());
        self.added.insert(key.to_string());
        ctx.add_entity(d);
    }

    #[allow(clippy::too_many_arguments)]
    fn number_sensor(
        &mut self,
        ctx: &mut Ctx,
        key: &str,
        name: &str,
        class: Option<&str>,
        unit_text: Option<&str>,
        state_class: StateClass,
        precision: u8,
        value: f64,
    ) {
        self.ensure(ctx, key, |this| {
            let mut d = entity::sensor(key, &this.name(name))
                .state_class(state_class)
                .precision(precision);
            if let Some(c) = class {
                d = d.device_class(c);
            }
            if let Some(u) = unit_text {
                d = d.unit(&unit(u));
            }
            d
        });
        ctx.set_number(key, Some(value));
    }

    fn telegram(&mut self, t: &Telegram, ctx: &mut Ctx) {
        if let Crc::Invalid { sent, computed } = t.crc {
            self.bad_crc += 1;
            if self.bad_crc <= 3 || self.bad_crc.is_power_of_two() {
                ctx.warn(format!(
                    "a telegram failed its checksum (sent {sent:04X}, computed {computed:04X}); skipped ({} so far)",
                    self.bad_crc
                ));
            }
            return;
        }
        self.last_telegram_ms = ctx.now_ms();
        self.backoff_ms = 1_000;
        if self.meter.is_empty() {
            self.meter = t.header.clone();
        }
        self.telegrams += 1;

        for d in DEFS {
            if let Some((v, u)) = t.line(d.obis).and_then(Line::number) {
                self.number_sensor(
                    ctx,
                    d.key,
                    d.name,
                    d.class,
                    u,
                    d.state_class,
                    d.precision,
                    v,
                );
            }
        }

        // Net power: import minus export, so rules can say "when power is below 0".
        if let Some((imp, u)) = t.line("1-0:1.7.0").and_then(Line::number) {
            let exp = t
                .line("1-0:2.7.0")
                .and_then(Line::number)
                .map_or(0.0, |(e, _)| e);
            let net = ((imp - exp) * 1000.0).round() / 1000.0;
            self.number_sensor(ctx, "power", "Power", POWER, u, M, 3, net);
        }

        if let Some(tariff) = t.line("0-0:96.14.0").and_then(|l| l.values.last()) {
            self.ensure(ctx, "tariff", |this| {
                entity::sensor("tariff", &this.name("Tariff")).icon("mdi:cash-clock")
            });
            let tariff = tariff.trim_start_matches('0');
            let tariff = if tariff.is_empty() { "0" } else { tariff };
            ctx.set_text("tariff", Some(tariff.to_string()));
        }

        self.sub_meters(t, ctx);

        if self.telegrams == 1 {
            ctx.info(format!(
                "reading meter {} ({} sensors, checksum {})",
                self.meter,
                self.added.len(),
                if t.crc == Crc::Valid {
                    "ok"
                } else {
                    "not sent"
                }
            ));
        }
    }

    /// M-Bus sub-meters on channels 1–4: `0-n:24.1.0` gives the device type (3 gas, 7 water),
    /// `0-n:24.2.1` the reading.
    fn sub_meters(&mut self, t: &Telegram, ctx: &mut Ctx) {
        for ch in 1..=4 {
            let reading = t
                .line(&format!("0-{ch}:24.2.1"))
                .or_else(|| t.line(&format!("0-{ch}:24.2.3")))
                .or_else(|| t.line(&format!("0-{ch}:24.3.0")));
            let Some((value, u)) = reading.and_then(Line::number) else {
                continue;
            };
            let device_type = t
                .line(&format!("0-{ch}:24.1.0"))
                .and_then(|l| l.values.last())
                .and_then(|v| v.trim().parse::<u32>().ok());
            let (kind, name) = match device_type {
                Some(7) => ("water", "Water"),
                Some(4) => ("heat", "Heat"),
                _ => ("gas", "Gas"),
            };
            let key = if ch == 1 {
                kind.to_string()
            } else {
                format!("{kind}_{ch}")
            };
            let name = if ch == 1 {
                name.to_string()
            } else {
                format!("{name} {ch}")
            };
            let class = match kind {
                "heat" => ENERGY,
                k => Some(k),
            };
            // DSMR 2.2 wraps the unit into an earlier group: `(m3)`.
            let u = u.or_else(|| {
                reading
                    .and_then(|l| l.values.iter().rev().nth(1))
                    .map(String::as_str)
                    .filter(|v| v.chars().all(|c| c.is_ascii_alphanumeric()))
            });
            self.number_sensor(ctx, &key, &name, class, u, T, 3, value);
        }
    }
}

enbygg_plugin::export!(P1);

#[cfg(test)]
mod tests;
