//! Discovery payloads may abbreviate their keys (`stat_t` for `state_topic`); HA's table.

/// Top-level keys.
const KEYS: &[(&str, &str)] = &[
    ("act_t", "action_topic"),
    ("act_tpl", "action_template"),
    ("atype", "automation_type"),
    ("avty", "availability"),
    ("avty_mode", "availability_mode"),
    ("avty_t", "availability_topic"),
    ("avty_tpl", "availability_template"),
    ("bri_cmd_t", "brightness_command_topic"),
    ("bri_cmd_tpl", "brightness_command_template"),
    ("bri_scl", "brightness_scale"),
    ("bri_stat_t", "brightness_state_topic"),
    ("bri_tpl", "brightness_template"),
    ("bri_val_tpl", "brightness_value_template"),
    ("clr_temp_cmd_tpl", "color_temp_command_template"),
    ("clr_temp_cmd_t", "color_temp_command_topic"),
    ("clr_temp_stat_t", "color_temp_state_topic"),
    ("clr_temp_tpl", "color_temp_template"),
    ("clr_temp_val_tpl", "color_temp_value_template"),
    ("clrm", "color_mode"),
    ("clrm_stat_t", "color_mode_state_topic"),
    ("clrm_val_tpl", "color_mode_value_template"),
    ("cmd_off_tpl", "command_off_template"),
    ("cmd_on_tpl", "command_on_template"),
    ("cmd_t", "command_topic"),
    ("cmd_tpl", "command_template"),
    ("cmps", "components"),
    ("def_ent_id", "default_entity_id"),
    ("dev", "device"),
    ("dev_cla", "device_class"),
    ("e", "encoding"),
    ("en", "enabled_by_default"),
    ("ent_cat", "entity_category"),
    ("ent_pic", "entity_picture"),
    ("exp_aft", "expire_after"),
    ("frc_upd", "force_update"),
    ("fx_cmd_t", "effect_command_topic"),
    ("fx_list", "effect_list"),
    ("fx_stat_t", "effect_state_topic"),
    ("fx_val_tpl", "effect_value_template"),
    ("ic", "icon"),
    ("json_attr", "json_attributes"),
    ("json_attr_t", "json_attributes_topic"),
    ("json_attr_tpl", "json_attributes_template"),
    ("max_kvn", "max_kelvin"),
    ("max_mirs", "max_mireds"),
    ("min_kvn", "min_kelvin"),
    ("min_mirs", "min_mireds"),
    ("o", "origin"),
    ("obj_id", "object_id"),
    ("off_dly", "off_delay"),
    ("on_cmd_type", "on_command_type"),
    ("ops", "options"),
    ("opt", "optimistic"),
    ("p", "platform"),
    ("pl", "payload"),
    ("pl_avail", "payload_available"),
    ("pl_not_avail", "payload_not_available"),
    ("pl_off", "payload_off"),
    ("pl_on", "payload_on"),
    ("pl_prs", "payload_press"),
    ("pl_rst", "payload_reset"),
    ("ret", "retain"),
    ("stat_cla", "state_class"),
    ("stat_off", "state_off"),
    ("stat_on", "state_on"),
    ("stat_t", "state_topic"),
    ("stat_tpl", "state_template"),
    ("stat_val_tpl", "state_value_template"),
    ("sug_dsp_prc", "suggested_display_precision"),
    ("sup_clrm", "supported_color_modes"),
    ("t", "topic"),
    ("uniq_id", "unique_id"),
    ("unit_of_meas", "unit_of_measurement"),
    ("val_tpl", "value_template"),
];

/// Keys inside `device`.
const DEVICE: &[(&str, &str)] = &[
    ("cns", "connections"),
    ("cu", "configuration_url"),
    ("hw", "hw_version"),
    ("ids", "identifiers"),
    ("mdl", "model"),
    ("mdl_id", "model_id"),
    ("mf", "manufacturer"),
    ("sa", "suggested_area"),
    ("sn", "serial_number"),
    ("sw", "sw_version"),
];

/// Keys inside `origin`.
const ORIGIN: &[(&str, &str)] = &[("sw", "sw_version"), ("url", "support_url")];

fn expand_with(obj: &mut serde_json::Map<String, serde_json::Value>, table: &[(&str, &str)]) {
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if let Some((_, long)) = table.iter().find(|(short, _)| *short == k)
            && !obj.contains_key(*long)
            && let Some(v) = obj.remove(&k)
        {
            obj.insert(long.to_string(), v);
        }
    }
}

/// Expand abbreviations in a discovery payload, in place: top level, `device`, `origin`,
/// `availability` entries, and each of a device payload's `components`.
pub fn expand(obj: &mut serde_json::Map<String, serde_json::Value>) {
    expand_with(obj, KEYS);
    if let Some(serde_json::Value::Object(d)) = obj.get_mut("device") {
        expand_with(d, DEVICE);
    }
    if let Some(serde_json::Value::Object(o)) = obj.get_mut("origin") {
        expand_with(o, ORIGIN);
    }
    if let Some(serde_json::Value::Array(list)) = obj.get_mut("availability") {
        for a in list {
            if let serde_json::Value::Object(a) = a {
                expand_with(a, KEYS);
            }
        }
    }
    if let Some(serde_json::Value::Object(cmps)) = obj.get_mut("components") {
        for c in cmps.values_mut() {
            if let serde_json::Value::Object(c) = c {
                expand(c);
            }
        }
    }
}

/// Replace `~` at the start or end of every `*topic` value with `base` (HA's rule).
pub fn apply_base(obj: &mut serde_json::Map<String, serde_json::Value>, base: &str) {
    let fill = |v: &mut serde_json::Value| {
        if let serde_json::Value::String(s) = v {
            if let Some(rest) = s.strip_prefix('~') {
                *s = format!("{base}{rest}");
            } else if let Some(rest) = s.strip_suffix('~') {
                *s = format!("{rest}{base}");
            }
        }
    };
    for (k, v) in obj.iter_mut() {
        if k.ends_with("topic") {
            fill(v);
        }
    }
    if let Some(serde_json::Value::Array(list)) = obj.get_mut("availability") {
        for a in list {
            if let Some(t) = a.get_mut("topic") {
                fill(t);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    #[test]
    fn abbreviations_and_base_topic() {
        let mut v = json!({
            "~": "tasmota/plug",
            "stat_t": "~/STATE",
            "cmd_t": "~/cmnd/POWER",
            "avty": [{"t": "~/LWT", "pl_avail": "Online"}],
            "dev": {"ids": ["abc"], "mf": "Tasmota"},
            "uniq_id": "plug_1"
        });
        let obj = v.as_object_mut().unwrap();
        expand(obj);
        let base = obj.remove("~").unwrap();
        apply_base(obj, base.as_str().unwrap());
        assert_eq!(
            v,
            json!({
                "state_topic": "tasmota/plug/STATE",
                "command_topic": "tasmota/plug/cmnd/POWER",
                "availability": [{"topic": "tasmota/plug/LWT", "payload_available": "Online"}],
                "device": {"identifiers": ["abc"], "manufacturer": "Tasmota"},
                "unique_id": "plug_1"
            })
        );
    }
}
