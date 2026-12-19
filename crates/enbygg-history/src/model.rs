//! What is stored: readings, attribute changes and statistics, and their entries in a block.

use std::collections::HashMap;
use std::sync::Arc;

use crate::codec::{self, Code, Reader};

/// Milliseconds since the Unix epoch.
pub type Ms = i64;

pub const MINUTE: Ms = 60_000;
pub const FIVE_MIN: Ms = 5 * MINUTE;
pub const HOUR: Ms = 60 * MINUTE;
pub const DAY: Ms = 24 * HOUR;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Num(f64),
    /// Any other state, `unavailable` and `unknown` included.
    Text(Arc<str>),
}

impl Val {
    /// A state as stored: a finite number when it reads as one.
    pub fn parse(state: &str) -> Self {
        match state.trim().parse::<f64>() {
            Ok(v) if v.is_finite() && !state.is_empty() => Val::Num(v),
            _ => Val::Text(state.into()),
        }
    }

    pub fn num(&self) -> Option<f64> {
        match self {
            Val::Num(v) => Some(*v),
            Val::Text(_) => None,
        }
    }

    /// The state as HA shows it.
    pub fn to_state(&self) -> String {
        match self {
            Val::Num(v) => format_num(*v),
            Val::Text(t) => t.to_string(),
        }
    }
}

/// Shortest form that reads back as the same number: `21.37`, `3`, `-0.5`.
pub fn format_num(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    format!("{v}")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub ts: Ms,
    pub val: Val,
}

/// The attributes, as JSON, from `ts` on.
#[derive(Debug, Clone, PartialEq)]
pub struct Attrs {
    pub ts: Ms,
    pub json: Arc<str>,
}

/// One period's statistics (HA's `statistics` and `statistics_short_term` rows). `mean`, `min`
/// and `max` for measurements; `state` (the reading at the end) and `sum` (everything counted
/// since recording began) for meters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Stat {
    pub start: Ms,
    pub mean: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub state: Option<f64>,
    pub sum: Option<f64>,
}

// Entries. Each starts with the series id and the number of items.

pub fn put_samples(out: &mut Vec<u8>, series: u32, samples: &[Sample]) {
    codec::put_uvar(out, u64::from(series));
    codec::put_uvar(out, samples.len() as u64);
    // The entry's own string table: text values point into it.
    let mut table: Vec<&str> = Vec::new();
    let mut index: HashMap<&str, u32> = HashMap::new();
    let codes: Vec<Code> = samples
        .iter()
        .map(|s| match &s.val {
            Val::Num(v) => Code::Num(*v),
            Val::Text(t) => Code::Text(*index.entry(t).or_insert_with(|| {
                table.push(t);
                (table.len() - 1) as u32
            })),
        })
        .collect();
    codec::put_uvar(out, table.len() as u64);
    for t in &table {
        codec::put_bytes(out, t.as_bytes());
    }
    let ts: Vec<Ms> = samples.iter().map(|s| s.ts).collect();
    codec::put_times(out, &ts);
    codec::put_values(out, &codes);
}

pub fn read_samples(r: &mut Reader<'_>) -> Option<(u32, Vec<Sample>)> {
    let series = u32::try_from(r.uvar()?).ok()?;
    let n = r.count()?;
    let k = r.count()?;
    let mut table: Vec<Arc<str>> = Vec::with_capacity(k.min(4096));
    for _ in 0..k {
        table.push(std::str::from_utf8(r.bytes()?).ok()?.into());
    }
    let ts = codec::read_times(r, n)?;
    let codes = codec::read_values(r, n)?;
    let samples = ts
        .into_iter()
        .zip(codes)
        .map(|(ts, c)| {
            Some(Sample {
                ts,
                val: match c {
                    Code::Num(v) => Val::Num(v),
                    Code::Text(i) => Val::Text(table.get(i as usize)?.clone()),
                },
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some((series, samples))
}

pub fn put_attrs(out: &mut Vec<u8>, series: u32, attrs: &[Attrs]) {
    codec::put_uvar(out, u64::from(series));
    codec::put_uvar(out, attrs.len() as u64);
    let mut prev = 0;
    for a in attrs {
        codec::put_ivar(out, a.ts - prev);
        prev = a.ts;
        codec::put_bytes(out, a.json.as_bytes());
    }
}

pub fn read_attrs(r: &mut Reader<'_>) -> Option<(u32, Vec<Attrs>)> {
    let series = u32::try_from(r.uvar()?).ok()?;
    let n = r.count()?;
    let mut out = Vec::with_capacity(n.min(1 << 16));
    let mut prev: Ms = 0;
    for _ in 0..n {
        prev = prev.checked_add(r.ivar()?)?;
        let json = std::str::from_utf8(r.bytes()?).ok()?;
        out.push(Attrs {
            ts: prev,
            json: json.into(),
        });
    }
    Some((series, out))
}

const HAS_MEAN: u8 = 1;
const HAS_SUM: u8 = 2;

pub fn put_stats(out: &mut Vec<u8>, series: u32, stats: &[Stat]) {
    codec::put_uvar(out, u64::from(series));
    codec::put_uvar(out, stats.len() as u64);
    let mut flags = 0;
    if stats.iter().any(|s| s.mean.is_some()) {
        flags |= HAS_MEAN;
    }
    if stats.iter().any(|s| s.sum.is_some()) {
        flags |= HAS_SUM;
    }
    out.push(flags);
    let ts: Vec<Ms> = stats.iter().map(|s| s.start).collect();
    codec::put_times(out, &ts);
    let col = |out: &mut Vec<u8>, f: fn(&Stat) -> Option<f64>| {
        let codes: Vec<Code> = stats
            .iter()
            .map(|s| Code::Num(f(s).unwrap_or(f64::NAN)))
            .collect();
        codec::put_values(out, &codes);
    };
    if flags & HAS_MEAN != 0 {
        col(out, |s| s.mean);
        col(out, |s| s.min);
        col(out, |s| s.max);
    }
    if flags & HAS_SUM != 0 {
        col(out, |s| s.state);
        col(out, |s| s.sum);
    }
}

pub fn read_stats(r: &mut Reader<'_>) -> Option<(u32, Vec<Stat>)> {
    let series = u32::try_from(r.uvar()?).ok()?;
    let n = r.count()?;
    let flags = r.u8()?;
    let ts = codec::read_times(r, n)?;
    let mut out: Vec<Stat> = ts
        .into_iter()
        .map(|start| Stat {
            start,
            ..Stat::default()
        })
        .collect();
    let mut col = |r: &mut Reader<'_>, set: fn(&mut Stat, Option<f64>)| -> Option<()> {
        let codes = codec::read_values(r, n)?;
        for (s, c) in out.iter_mut().zip(codes) {
            let v = match c {
                Code::Num(v) if !v.is_nan() => Some(v),
                _ => None,
            };
            set(s, v);
        }
        Some(())
    };
    if flags & HAS_MEAN != 0 {
        col(r, |s, v| s.mean = v)?;
        col(r, |s, v| s.min = v)?;
        col(r, |s, v| s.max = v)?;
    }
    if flags & HAS_SUM != 0 {
        col(r, |s, v| s.state = v)?;
        col(r, |s, v| s.sum = v)?;
    }
    Some((series, out))
}

/// Round away float noise so values keep few decimals (and encode small).
pub fn tidy(v: f64, decimals: i32) -> f64 {
    let p = 10f64.powi(decimals);
    let r = (v * p).round() / p;
    if r.is_finite() { r } else { v }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_roundtrip() {
        let samples = vec![
            Sample {
                ts: 1000,
                val: Val::Num(21.5),
            },
            Sample {
                ts: 11_000,
                val: Val::Text("unavailable".into()),
            },
            Sample {
                ts: 21_000,
                val: Val::Num(21.25),
            },
            Sample {
                ts: 31_000,
                val: Val::Text("unavailable".into()),
            },
        ];
        let mut b = Vec::new();
        put_samples(&mut b, 7, &samples);
        let attrs = vec![
            Attrs {
                ts: 5,
                json: r#"{"unit_of_measurement":"°C"}"#.into(),
            },
            Attrs {
                ts: 900,
                json: "{}".into(),
            },
        ];
        put_attrs(&mut b, 8, &attrs);
        let stats = vec![
            Stat {
                start: 0,
                mean: Some(1.5),
                min: Some(1.0),
                max: Some(2.0),
                ..Stat::default()
            },
            Stat {
                start: FIVE_MIN,
                mean: None,
                min: None,
                max: None,
                state: Some(3.0),
                sum: Some(0.25),
            },
        ];
        put_stats(&mut b, 9, &stats);
        let mut r = Reader::new(&b);
        assert_eq!(read_samples(&mut r), Some((7, samples)));
        assert_eq!(read_attrs(&mut r), Some((8, attrs)));
        assert_eq!(read_stats(&mut r), Some((9, stats)));
        assert!(r.done());
    }

    #[test]
    fn states_parse_and_print() {
        assert_eq!(Val::parse("21.37"), Val::Num(21.37));
        assert_eq!(Val::parse("21.37").to_state(), "21.37");
        assert_eq!(Val::parse("-0").to_state(), "0");
        assert_eq!(Val::parse("on"), Val::Text("on".into()));
        assert_eq!(Val::parse("nan"), Val::Text("nan".into()));
        assert_eq!(Val::parse("inf"), Val::Text("inf".into()));
        assert_eq!(Val::parse(""), Val::Text("".into()));
    }
}
