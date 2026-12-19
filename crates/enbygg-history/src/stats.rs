//! Statistics as readings arrive: no reading back of raw data.
//!
//! Measurements get a time-weighted mean (each value counts for as long as it held), min and max
//! per 5 minutes and per hour. Meters (`state_class` `total` or `total_increasing`) get HA's
//! `state` (the reading at the end of the period) and `sum` (everything counted since recording
//! began, across meter resets), which is what HA's Energy dashboard reads.

use serde::{Deserialize, Serialize};

use crate::model::{Ms, Stat, tidy};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    #[default]
    Measurement,
    Total,
    TotalIncreasing,
}

impl Class {
    pub fn from_attr(state_class: Option<&str>) -> Self {
        match state_class {
            Some("total") => Class::Total,
            Some("total_increasing") => Class::TotalIncreasing,
            _ => Class::Measurement,
        }
    }

    pub fn is_meter(self) -> bool {
        self != Class::Measurement
    }
}

/// A meter's running total, kept across restarts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Meter {
    pub sum: f64,
    pub last: Option<f64>,
    /// The `last_reset` attribute of `total` sensors: a new one starts a new cycle.
    pub last_reset: Option<String>,
}

impl Meter {
    /// Count a new reading.
    pub fn feed(&mut self, class: Class, v: f64, last_reset: Option<&str>) {
        let Some(old) = self.last else {
            self.last = Some(v);
            self.last_reset = last_reset.map(str::to_string);
            return;
        };
        match class {
            Class::TotalIncreasing => {
                if v >= old {
                    self.sum += v - old;
                } else if v < old * 0.9 {
                    // A drop of more than 10%: the meter was reset and counts from zero again.
                    self.sum += v;
                } else {
                    // A small drop is a glitch: keep counting from the higher reading.
                    return;
                }
            }
            Class::Total => {
                if last_reset.is_some() && last_reset != self.last_reset.as_deref() {
                    self.sum += v;
                    self.last_reset = last_reset.map(str::to_string);
                } else {
                    self.sum += v - old;
                }
            }
            Class::Measurement => return,
        }
        self.sum = tidy(self.sum, 6);
        self.last = Some(v);
    }
}

/// One period length's running mean, min and max.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Acc {
    pub len: Ms,
    pub start: Ms,
    wsum: f64,
    dur: Ms,
    min: f64,
    max: f64,
    seen: bool,
    /// Integrated up to here.
    upto: Ms,
}

impl Acc {
    pub fn new(len: Ms, now: Ms) -> Self {
        let start = now.div_euclid(len) * len;
        Self {
            len,
            start,
            wsum: 0.0,
            dur: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            seen: false,
            upto: start,
        }
    }

    fn integrate(&mut self, held: Option<f64>, to: Ms) {
        let from = self.upto.max(self.start);
        if let Some(v) = held
            && to > from
        {
            self.wsum += v * (to - from) as f64;
            self.dur += to - from;
        }
        self.upto = self.upto.max(to);
    }

    fn see(&mut self, v: f64) {
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.seen = true;
    }

    /// Close every period that ended by `now`, carrying `held` (the value in force) into each.
    /// `meter` gives the meter's state and sum for the records.
    pub fn advance(
        &mut self,
        now: Ms,
        held: Option<f64>,
        meter: Option<&Meter>,
        out: &mut Vec<Stat>,
    ) {
        while now >= self.start + self.len {
            let end = self.start + self.len;
            self.integrate(held, end);
            if self.seen || self.dur > 0 {
                let mean = if self.dur > 0 {
                    self.wsum / self.dur as f64
                } else {
                    self.min
                };
                let meter = meter.filter(|m| m.last.is_some());
                out.push(Stat {
                    start: self.start,
                    mean: meter.is_none().then(|| tidy(mean, 4)),
                    min: meter.is_none().then_some(self.min),
                    max: meter.is_none().then_some(self.max),
                    state: meter.and_then(|m| m.last),
                    sum: meter.map(|m| m.sum),
                });
            }
            self.start = end;
            self.wsum = 0.0;
            self.dur = 0;
            self.min = f64::INFINITY;
            self.max = f64::NEG_INFINITY;
            self.seen = false;
            self.upto = end;
            match held {
                Some(v) => self.see(v),
                // Nothing in force: jump over the empty periods.
                None => {
                    self.start = now.div_euclid(self.len) * self.len;
                    self.upto = self.start;
                }
            }
        }
    }

    /// A new value at `ts`; `held` is the one in force until now.
    pub fn feed(&mut self, ts: Ms, held: Option<f64>, new: Option<f64>) {
        self.integrate(held, ts);
        if let Some(v) = new {
            self.see(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FIVE_MIN;

    #[test]
    fn time_weighted_mean_min_max() {
        let mut a = Acc::new(FIVE_MIN, 0);
        let mut out = Vec::new();
        // 10 for one minute, then 20 for four.
        a.feed(0, None, Some(10.0));
        a.feed(60_000, Some(10.0), Some(20.0));
        a.advance(FIVE_MIN, Some(20.0), None, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].mean, Some(18.0));
        assert_eq!((out[0].min, out[0].max), (Some(10.0), Some(20.0)));
        // The next period: 20 carried in, no new readings.
        a.advance(3 * FIVE_MIN, Some(20.0), None, &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[2],
            Stat {
                start: 2 * FIVE_MIN,
                mean: Some(20.0),
                min: Some(20.0),
                max: Some(20.0),
                state: None,
                sum: None
            }
        );
        // Unavailable: nothing until a value comes back.
        a.feed(3 * FIVE_MIN + 1000, Some(20.0), None);
        a.advance(10 * FIVE_MIN, None, None, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(a.start, 10 * FIVE_MIN);
    }

    #[test]
    fn meters_count_across_resets_and_ignore_glitches() {
        let mut m = Meter::default();
        for v in [100.0, 101.5, 101.4, 103.0, 0.5, 2.0] {
            m.feed(Class::TotalIncreasing, v, None);
        }
        // +1.5, glitch ignored, +1.5 (from 101.5), reset: +0.5, +1.5.
        assert!((m.sum - 5.0).abs() < 1e-9, "{}", m.sum);
        let mut t = Meter::default();
        t.feed(Class::Total, 5.0, Some("2026-12-01"));
        t.feed(Class::Total, 7.0, Some("2026-12-01"));
        t.feed(Class::Total, 6.0, Some("2026-12-01"));
        t.feed(Class::Total, 1.0, Some("2026-12-02"));
        assert!((t.sum - 2.0).abs() < 1e-9, "{}", t.sum);
    }
}
