//! Where a value sits in an MQTT message, read from a discovery message's `value_template`.
//!
//! enbygg has no template engine. Almost every device that announces itself only uses the
//! template to point at a field (`{{ value_json.temperature }}`), sometimes with a number
//! conversion or rounding. Those are read here as plain data; anything else is reported as not
//! supported, by name, instead of being guessed at.

use serde_json::Value as Json;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    /// `float` / `int`: the value as a number.
    Float,
    Int,
    /// `round(n)`.
    Round(u32),
    /// `lower` / `upper`, for text such as `"ON"`.
    Lower,
    Upper,
}

/// The message as is (`None`), or a field in it, and what to do with the result.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ValuePath {
    pub json: Option<Vec<Step>>,
    pub filters: Vec<Filter>,
}

/// What came out of a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Got {
    Number(f64),
    Text(String),
    Missing,
}

impl ValuePath {
    /// Read `{{ value }}`, `{{ value_json.a.b }}`, `{{ value_json['a'][0] | float | round(1) }}`.
    /// `Err` names what enbygg does not run.
    pub fn parse(template: Option<&str>) -> Result<Self, String> {
        let Some(t) = template.map(str::trim).filter(|t| !t.is_empty()) else {
            return Ok(Self::default());
        };
        let inner = t
            .strip_prefix("{{")
            .and_then(|r| r.strip_suffix("}}"))
            .map(str::trim)
            .filter(|i| !i.contains("{{") && !i.contains("{%"))
            .ok_or_else(|| format!("the template `{t}` is more than a field to read"))?;
        let mut parts = inner.split('|').map(str::trim);
        let expr = parts.next().unwrap_or_default();
        let json = if expr == "value" {
            None
        } else if let Some(rest) = expr.strip_prefix("value_json") {
            Some(
                path(rest)
                    .ok_or_else(|| format!("the template `{t}` is more than a field to read"))?,
            )
        } else {
            return Err(format!("the template `{t}` is more than a field to read"));
        };
        let mut filters = Vec::new();
        for f in parts {
            let (name, arg) = match f.split_once('(') {
                Some((n, a)) => (n.trim(), a.strip_suffix(')').map(str::trim)),
                None => (f, None),
            };
            filters.push(match (name, arg) {
                ("float", _) => Filter::Float,
                ("int", _) => Filter::Int,
                ("round", None) => Filter::Round(0),
                ("round", Some(a)) => Filter::Round(
                    a.split(',')
                        .next()
                        .and_then(|n| n.trim().parse().ok())
                        .ok_or_else(|| format!("`{f}` in the template `{t}` is not understood"))?,
                ),
                ("lower", None) => Filter::Lower,
                ("upper", None) => Filter::Upper,
                _ => {
                    return Err(format!(
                        "the filter `{f}` in the template `{t}` is not supported"
                    ));
                }
            });
        }
        Ok(Self { json, filters })
    }

    /// Apply to a message's payload.
    pub fn read(&self, payload: &str) -> Got {
        let mut v = match &self.json {
            None => Json::String(payload.trim().to_string()),
            Some(steps) => {
                let Ok(mut v) = serde_json::from_str::<Json>(payload) else {
                    return Got::Missing;
                };
                for s in steps {
                    let next = match s {
                        Step::Key(k) => v.get(k.as_str()).cloned(),
                        Step::Index(i) => v.get(*i).cloned(),
                    };
                    match next {
                        Some(n) => v = n,
                        None => return Got::Missing,
                    }
                }
                v
            }
        };
        for f in &self.filters {
            v = match f {
                Filter::Float | Filter::Int => match number(&v) {
                    Some(n) if *f == Filter::Int => Json::from(n.trunc()),
                    Some(n) => Json::from(n),
                    None => return Got::Missing,
                },
                Filter::Round(d) => match number(&v) {
                    Some(n) => {
                        let p = 10f64.powi(*d as i32);
                        Json::from((n * p).round() / p)
                    }
                    None => return Got::Missing,
                },
                Filter::Lower => Json::String(text(&v).to_lowercase()),
                Filter::Upper => Json::String(text(&v).to_uppercase()),
            };
        }
        match &v {
            Json::Null => Got::Missing,
            Json::Number(n) => n.as_f64().map_or(Got::Missing, Got::Number),
            other => Got::Text(text(other)),
        }
    }
}

fn number(v: &Json) -> Option<f64> {
    match v {
        Json::Number(n) => n.as_f64(),
        Json::String(s) => s.trim().parse().ok(),
        Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn text(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `.a.b[0]['c d']["e"]` after `value_json`.
fn path(mut s: &str) -> Option<Vec<Step>> {
    let mut out = Vec::new();
    loop {
        s = s.trim_start();
        if s.is_empty() {
            return Some(out);
        }
        if let Some(rest) = s.strip_prefix('.') {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            out.push(Step::Key(rest[..end].to_string()));
            s = &rest[end..];
        } else {
            let rest = s.strip_prefix('[')?;
            let close = rest.find(']')?;
            let inside = rest[..close].trim();
            let quoted = inside
                .strip_prefix('\'')
                .and_then(|i| i.strip_suffix('\''))
                .or_else(|| inside.strip_prefix('"').and_then(|i| i.strip_suffix('"')));
            out.push(match quoted {
                Some(k) => Step::Key(k.to_string()),
                None => Step::Index(inside.parse().ok()?),
            });
            s = &rest[close + 1..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_and_simple_conversions_are_read() {
        let p = ValuePath::parse(Some("{{ value_json.outdoor_temp }}")).unwrap();
        assert_eq!(p.read(r#"{"outdoor_temp": -3}"#), Got::Number(-3.0));
        assert_eq!(p.read(r#"{"other": 1}"#), Got::Missing);
        assert_eq!(p.read("not json"), Got::Missing);

        let p = ValuePath::parse(Some("{{value_json['ENERGY']['Power']}}")).unwrap();
        assert_eq!(
            p.read(r#"{"ENERGY":{"Power":"12.5"}}"#),
            Got::Text("12.5".into())
        );

        let p = ValuePath::parse(Some("{{ value_json.t | float | round(1) }}")).unwrap();
        assert_eq!(p.read(r#"{"t":"21.456"}"#), Got::Number(21.5));

        let p = ValuePath::parse(Some("{{ value_json.list[1] }}")).unwrap();
        assert_eq!(p.read(r#"{"list":[1,2]}"#), Got::Number(2.0));

        assert_eq!(
            ValuePath::parse(None).unwrap().read(" ON\n"),
            Got::Text("ON".into())
        );
        assert_eq!(
            ValuePath::parse(Some("{{ value | upper }}"))
                .unwrap()
                .read("on"),
            Got::Text("ON".into())
        );
    }

    #[test]
    fn real_templates_are_refused_by_name() {
        for t in [
            "{{ value_json.t * 1.8 + 32 }}",
            "{% if value == '1' %}ON{% else %}OFF{% endif %}",
            "{{ states('sensor.x') }}",
            "{{ value_json.t | default(0) }}",
        ] {
            let e = ValuePath::parse(Some(t)).unwrap_err();
            assert!(e.contains(t), "{e}");
        }
    }
}
