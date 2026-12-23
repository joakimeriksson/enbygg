//! The node's settings: Wi-Fi, broker, key, name and time zone. Kept in NVS (namespace
//! `enbygg`), set over the serial console (`set wifi_ssid Home`), with defaults from the build
//! (`ENBYGG_WIFI_SSID=… cargo build`), which suit a test board or the emulator.

use esp_idf_svc::nvs::{EspNvs, NvsDefault};

/// Every setting: its NVS key, the build-time default, and whether it is secret.
pub const KEYS: &[(&str, Option<&str>, bool)] = &[
    ("wifi_ssid", option_env!("ENBYGG_WIFI_SSID"), false),
    ("wifi_pass", option_env!("ENBYGG_WIFI_PASS"), true),
    ("mqtt_host", option_env!("ENBYGG_MQTT_HOST"), false),
    ("mqtt_port", option_env!("ENBYGG_MQTT_PORT"), false),
    ("mqtt_user", option_env!("ENBYGG_MQTT_USER"), false),
    ("mqtt_pass", option_env!("ENBYGG_MQTT_PASS"), true),
    ("key", option_env!("ENBYGG_NODE_KEY"), true),
    ("name", option_env!("ENBYGG_NODE_NAME"), false),
    // Minutes east of UTC, and whether EU summer time applies (Sweden: 60 and 1).
    ("utc_offset", option_env!("ENBYGG_UTC_OFFSET"), false),
    ("eu_dst", option_env!("ENBYGG_EU_DST"), false),
    // 1 turns every digital input around; 1 turns the screen upside down (boards with one).
    ("invert_inputs", None, false),
    ("flip_display", None, false),
];

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub wifi_ssid: String,
    pub wifi_pass: String,
    pub mqtt_host: String,
    pub mqtt_port: u16,
    pub mqtt_user: Option<String>,
    pub mqtt_pass: Option<String>,
    pub key: Option<Vec<u8>>,
    pub name: String,
    pub utc_offset_min: i64,
    pub eu_dst: bool,
}

pub fn get(nvs: &EspNvs<NvsDefault>, key: &str) -> Option<String> {
    let mut buf = [0u8; 160];
    let stored = nvs
        .get_str(key, &mut buf)
        .ok()
        .flatten()
        .map(str::to_string);
    stored
        .or_else(|| {
            KEYS.iter()
                .find(|(k, _, _)| *k == key)
                .and_then(|(_, d, _)| d.map(str::to_string))
        })
        .filter(|v| !v.is_empty())
}

pub fn set(nvs: &mut EspNvs<NvsDefault>, key: &str, value: &str) -> Result<(), String> {
    if !KEYS.iter().any(|(k, _, _)| *k == key) {
        let names: Vec<&str> = KEYS.iter().map(|(k, _, _)| *k).collect();
        return Err(format!(
            "no setting `{key}`; the settings are {}",
            names.join(", ")
        ));
    }
    if key == "key"
        && !value.is_empty()
        && enbygg_plc_node::protocol::from_hex(value).is_none_or(|k| k.len() != 32)
    {
        return Err("the key is 64 hex digits, as `enbygg plc-key <id>` prints it".into());
    }
    nvs.set_str(key, value).map_err(|e| e.to_string())
}

impl Settings {
    pub fn load(nvs: &EspNvs<NvsDefault>, id: &str) -> Self {
        let offset: i64 = get(nvs, "utc_offset")
            .and_then(|v| v.parse().ok())
            .unwrap_or(60);
        Self {
            wifi_ssid: get(nvs, "wifi_ssid").unwrap_or_default(),
            wifi_pass: get(nvs, "wifi_pass").unwrap_or_default(),
            mqtt_host: get(nvs, "mqtt_host").unwrap_or_default(),
            mqtt_port: get(nvs, "mqtt_port")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1883),
            mqtt_user: get(nvs, "mqtt_user"),
            mqtt_pass: get(nvs, "mqtt_pass"),
            key: get(nvs, "key").and_then(|k| enbygg_plc_node::protocol::from_hex(&k)),
            name: get(nvs, "name")
                .unwrap_or_else(|| format!("PLC node {}", &id[id.len().saturating_sub(6)..])),
            utc_offset_min: offset,
            eu_dst: get(nvs, "eu_dst")
                .map(|v| v == "1" || v == "true")
                .unwrap_or(offset == 60),
        }
    }
}
