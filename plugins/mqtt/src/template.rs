//! HA value templates (`{{ value_json.temperature | float(0) | round(1) }}`), rendered the way
//! Home Assistant does: `value` is the payload text, `value_json` the payload parsed as JSON,
//! and Python's spelling of `True`, `False` and `None` in the output.

use std::collections::HashMap;

use minijinja::value::{Value, ValueKind};
use minijinja::{Environment, Error, ErrorKind, UndefinedBehavior};

pub struct Templates {
    env: Environment<'static>,
    names: HashMap<String, String>,
}

impl Default for Templates {
    fn default() -> Self {
        Self::new()
    }
}

fn python_formatter(
    out: &mut minijinja::Output,
    state: &minijinja::State,
    value: &Value,
) -> Result<(), Error> {
    match value.kind() {
        ValueKind::Bool => out.write_str(if value.is_true() { "True" } else { "False" })?,
        ValueKind::None => out.write_str("None")?,
        _ => minijinja::escape_formatter(out, state, value)?,
    }
    Ok(())
}

fn number(v: &Value) -> Option<f64> {
    match v.kind() {
        ValueKind::Number => f64::try_from(v.clone()).ok(),
        ValueKind::Bool => Some(if v.is_true() { 1.0 } else { 0.0 }),
        ValueKind::String => v.as_str()?.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn no_default(filter: &str, v: &Value) -> Error {
    Error::new(
        ErrorKind::InvalidOperation,
        format!("{filter} got invalid input {v} and no default was given"),
    )
}

impl Templates {
    pub fn new() -> Self {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Lenient);
        env.set_formatter(python_formatter);
        env.add_filter("float", |v: Value, default: Option<Value>| {
            match number(&v) {
                Some(n) => Ok(Value::from(n)),
                None => default.ok_or_else(|| no_default("float", &v)),
            }
        });
        env.add_filter("int", |v: Value, default: Option<Value>| {
            let parsed = match v.kind() {
                ValueKind::String => v.as_str().and_then(|s| {
                    let s = s.trim();
                    s.parse::<i64>()
                        .ok()
                        .or_else(|| s.parse::<f64>().ok().map(|f| f.trunc() as i64))
                }),
                _ => number(&v).map(|f| f.trunc() as i64),
            };
            match parsed {
                Some(n) => Ok(Value::from(n)),
                None => default.ok_or_else(|| no_default("int", &v)),
            }
        });
        env.add_filter("bool", |v: Value, default: Option<Value>| {
            let b = match v.kind() {
                ValueKind::Bool => Some(v.is_true()),
                ValueKind::Number => number(&v).map(|n| n != 0.0),
                ValueKind::String => match v.as_str().map(|s| s.trim().to_lowercase()).as_deref() {
                    Some("true" | "yes" | "on" | "enable" | "1") => Some(true),
                    Some("false" | "no" | "off" | "disable" | "0" | "none") => Some(false),
                    _ => None,
                },
                ValueKind::None => Some(false),
                _ => None,
            };
            match b {
                Some(b) => Ok(Value::from(b)),
                None => default.ok_or_else(|| no_default("bool", &v)),
            }
        });
        env.add_filter("is_defined", |v: Value| {
            if v.is_undefined() {
                Err(Error::new(
                    ErrorKind::UndefinedError,
                    "is_defined: value is undefined",
                ))
            } else {
                Ok(v)
            }
        });
        env.add_filter("from_json", |v: String| {
            serde_json::from_str::<serde_json::Value>(&v)
                .map(|j| Value::from_serialize(&j))
                .map_err(|e| Error::new(ErrorKind::InvalidOperation, e.to_string()))
        });
        env.add_filter("iif", |v: Value, yes: Option<Value>, no: Option<Value>| {
            if v.is_true() {
                yes.unwrap_or(Value::from(true))
            } else {
                no.unwrap_or(Value::from(false))
            }
        });
        env.add_function("float", |v: Value, default: Option<Value>| {
            match number(&v) {
                Some(n) => Ok(Value::from(n)),
                None => default.ok_or_else(|| no_default("float", &v)),
            }
        });
        Self {
            env,
            names: HashMap::new(),
        }
    }

    /// Render `source` for a received payload. `Err` holds a message for the log.
    pub fn render(&mut self, source: &str, payload: &str) -> Result<String, String> {
        let value_json = serde_json::from_str::<serde_json::Value>(payload)
            .ok()
            .map(|j| Value::from_serialize(&j))
            .unwrap_or(Value::UNDEFINED);
        self.render_with(
            source,
            &[("value", Value::from(payload)), ("value_json", value_json)],
        )
    }

    /// Render with arbitrary variables (command templates use `value`).
    pub fn render_with(&mut self, source: &str, vars: &[(&str, Value)]) -> Result<String, String> {
        let name = match self.names.get(source) {
            Some(n) => n.clone(),
            None => {
                let name = format!("t{}", self.names.len());
                self.env
                    .add_template_owned(name.clone(), source.to_string())
                    .map_err(|e| format!("template {source:?}: {e}"))?;
                self.names.insert(source.to_string(), name.clone());
                name
            }
        };
        let t = self.env.get_template(&name).map_err(|e| e.to_string())?;
        let ctx: std::collections::BTreeMap<&str, Value> = vars.iter().cloned().collect();
        t.render(ctx)
            .map(|s| s.trim().to_string())
            .map_err(|e| format!("template {source:?}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn renders_like_home_assistant() {
        let mut t = Templates::new();
        let p =
            r#"{"temperature": 21.46, "occupancy": true, "state": "ON", "ENERGY": {"Power": 12}}"#;
        assert_eq!(
            t.render("{{ value_json.temperature }}", p).unwrap(),
            "21.46"
        );
        assert_eq!(
            t.render("{{ value_json.temperature | round(1) }}", p)
                .unwrap(),
            "21.5"
        );
        assert_eq!(t.render("{{ value_json.occupancy }}", p).unwrap(), "True");
        assert_eq!(
            t.render("{{ value_json['ENERGY'].Power }}", p).unwrap(),
            "12"
        );
        assert_eq!(t.render("{{ value_json.missing }}", p).unwrap(), "");
        assert_eq!(
            t.render("{{ value_json.missing | default('x') }}", p)
                .unwrap(),
            "x"
        );
        assert_eq!(
            t.render("{{ value | float(0) * 2 }}", "1.5").unwrap(),
            "3.0"
        );
        assert_eq!(t.render("{{ value | int }}", "7.9").unwrap(), "7");
        assert!(t.render("{{ value | float }}", "abc").is_err());
        assert_eq!(t.render("{{ value | float(0) }}", "abc").unwrap(), "0");
        assert_eq!(
            t.render(
                "{{ 'online' if value_json.state == 'ON' else 'offline' }}",
                p
            )
            .unwrap(),
            "online"
        );
        assert_eq!(
            t.render("{{ value_json is defined }}", "not json").unwrap(),
            "False"
        );
        assert_eq!(t.render("{{ value_json.state | lower }}", p).unwrap(), "on");
    }
}
