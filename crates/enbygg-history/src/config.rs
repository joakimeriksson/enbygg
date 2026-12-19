//! `[history]` in enbygg.toml.
//!
//! ```toml
//! [history]
//! budget_mb = 1024        # all history together; the oldest detail goes first
//! keep_raw = "30d"        # every reading
//! keep_5min = "1y"        # 5-minute mean, min and max
//! keep_hourly = "forever" # hourly mean, min and max, and meter totals
//! max_points = 2000       # points per line sent to a graph
//! downsample = "lttb"     # how lines are thinned: "lttb", "minmax" or "none"
//! exclude = ["sensor.*_linkquality"]
//!
//! [history.entity."sensor.electricity_price"]
//! keep_raw = "forever"
//!
//! [history.entity."sensor.*_power"]
//! min_interval = "30s"    # at most one reading every 30 s (statistics still see them all)
//! ```

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::{DAY, HOUR, MINUTE, Ms};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    pub enabled: bool,
    pub budget_mb: u64,
    /// How often readings are written to disk. Longer is kinder to SD cards and flash; a power
    /// cut loses at most this much.
    pub flush: Duration,
    pub keep_raw: Keep,
    pub keep_5min: Keep,
    pub keep_hourly: Keep,
    pub max_points: usize,
    pub downsample: Downsample,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Rules for single entities, by entity id or a pattern with `*`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub entity: BTreeMap<String, EntityRule>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            budget_mb: 1024,
            flush: Duration(MINUTE),
            keep_raw: Keep::For(30 * DAY),
            keep_5min: Keep::For(365 * DAY),
            keep_hourly: Keep::Forever,
            max_points: 2000,
            downsample: Downsample::Lttb,
            exclude: Vec::new(),
            entity: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct EntityRule {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_raw: Option<Keep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_interval: Option<Duration>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Downsample {
    /// Largest-Triangle-Three-Buckets: keeps the shape, peaks and dips of a line.
    #[default]
    Lttb,
    /// The lowest and highest reading in each slice of time: keeps every extreme.
    Minmax,
    None,
}

/// How long something is kept: `"30d"`, `"12h"`, `"2w"`, `"1y"`, `"forever"` or `"none"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    For(Ms),
    Forever,
}

impl Keep {
    pub fn ms(self) -> Option<Ms> {
        match self {
            Keep::For(ms) => Some(ms),
            Keep::Forever => None,
        }
    }

    /// Whether data that ended at `end` is past keeping at `now`.
    pub fn expired(self, end: Ms, now: Ms) -> bool {
        self.ms().is_some_and(|k| end <= now - k)
    }
}

/// A span of time: `"30s"`, `"5m"`, `"1h"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Duration(pub Ms);

fn parse_span(s: &str) -> Result<Ms, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: i64 = n
        .parse()
        .map_err(|_| format!("`{s}`: expected a number and a unit, like 30d or 12h"))?;
    let unit_ms = match unit.trim() {
        "ms" => 1,
        "s" => 1000,
        "m" | "min" => MINUTE,
        "h" => HOUR,
        "d" => DAY,
        "w" => 7 * DAY,
        "y" => 365 * DAY,
        "" => DAY,
        u => return Err(format!("`{s}`: unknown unit `{u}`; use s, m, h, d, w or y")),
    };
    n.checked_mul(unit_ms)
        .ok_or_else(|| format!("`{s}` is too long"))
}

fn show_span(ms: Ms) -> String {
    for (unit, len) in [
        ("y", 365 * DAY),
        ("w", 7 * DAY),
        ("d", DAY),
        ("h", HOUR),
        ("m", MINUTE),
        ("s", 1000),
    ] {
        if ms % len == 0 && ms >= len {
            return format!("{}{unit}", ms / len);
        }
    }
    format!("{ms}ms")
}

impl<'de> Deserialize<'de> for Keep {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        match s.trim() {
            "forever" => Ok(Keep::Forever),
            "none" | "0" => Ok(Keep::For(0)),
            other => parse_span(other)
                .map(Keep::For)
                .map_err(serde::de::Error::custom),
        }
    }
}

impl Serialize for Keep {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Keep::Forever => s.serialize_str("forever"),
            Keep::For(0) => s.serialize_str("none"),
            Keep::For(ms) => s.serialize_str(&show_span(*ms)),
        }
    }
}

impl<'de> Deserialize<'de> for Duration {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        parse_span(&s)
            .map(Duration)
            .map_err(serde::de::Error::custom)
    }
}

impl Serialize for Duration {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&show_span(self.0))
    }
}

/// `*` matches any run of characters.
pub fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    for (i, p) in parts.iter().enumerate() {
        if i == 0 {
            let Some(r) = rest.strip_prefix(p) else {
                return false;
            };
            rest = r;
        } else if i == parts.len() - 1 {
            return rest.ends_with(p);
        } else {
            let Some(at) = rest.find(p) else { return false };
            rest = &rest[at + p.len()..];
        }
    }
    true
}

/// What applies to one entity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rule {
    pub record: bool,
    pub keep_raw: Keep,
    pub min_interval: Ms,
}

impl HistoryConfig {
    /// The rule for an entity: exact ids win over patterns, longer patterns over shorter.
    pub fn rule(&self, entity_id: &str) -> Rule {
        let mut r = Rule {
            record: !self.exclude.iter().any(|p| glob(p, entity_id)),
            keep_raw: self.keep_raw,
            min_interval: 0,
        };
        let mut matches: Vec<(&String, &EntityRule)> = self
            .entity
            .iter()
            .filter(|(p, _)| glob(p, entity_id))
            .collect();
        matches.sort_by_key(|(p, _)| (!p.contains('*'), p.len()));
        for (_, e) in matches {
            if let Some(v) = e.record {
                r.record = v;
            }
            if let Some(v) = e.keep_raw {
                r.keep_raw = v;
            }
            if let Some(v) = e.min_interval {
                r.min_interval = v.0;
            }
        }
        r
    }

    pub fn budget_bytes(&self) -> u64 {
        self.budget_mb.saturating_mul(1024 * 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_applies_rules() {
        let c: HistoryConfig = toml_like(
            r#"{"budget_mb": 4, "keep_raw": "7d", "keep_hourly": "forever", "flush": "5m",
                "exclude": ["sensor.*_linkquality"],
                "entity": {"sensor.price": {"keep_raw": "forever"},
                           "sensor.*_power": {"min_interval": "30s"},
                           "sensor.noisy_power": {"record": false}}}"#,
        );
        assert_eq!(c.keep_raw, Keep::For(7 * DAY));
        assert_eq!(c.flush, Duration(5 * MINUTE));
        assert_eq!(c.rule("sensor.price").keep_raw, Keep::Forever);
        assert_eq!(c.rule("sensor.oven_power").min_interval, 30_000);
        assert!(!c.rule("sensor.noisy_power").record);
        assert!(!c.rule("sensor.bulb_linkquality").record);
        assert!(c.rule("light.hall").record);
        assert!(
            glob("*", "x") && glob("a*c", "abbc") && !glob("a*c", "abcd") && glob("*_x*", "a_xy")
        );
        let back = serde_json::to_value(&c).unwrap();
        assert_eq!(back["keep_raw"], "1w");
        assert_eq!(back["keep_5min"], "1y");
        assert!(
            serde_json::from_value::<HistoryConfig>(serde_json::json!({"keep_raw": "3x"})).is_err()
        );
    }

    fn toml_like(json: &str) -> HistoryConfig {
        serde_json::from_str(json).unwrap()
    }
}
