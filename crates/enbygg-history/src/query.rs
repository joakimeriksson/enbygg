//! Reading history back: HA's history and statistics queries, and graph lines.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::Serialize;

use crate::codec::Kind;
use crate::config::Downsample;
use crate::downsample;
use crate::model::{Attrs, FIVE_MIN, HOUR, Ms, Sample, Stat, Val};
use crate::store::{Entry, Tier};
use crate::{Batch, History, Meta};

/// The periods HA's `recorder/statistics_during_period` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    FiveMin,
    Hour,
    Day,
    Week,
    Month,
    Year,
}

impl Period {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "5minute" => Period::FiveMin,
            "hour" => Period::Hour,
            "day" => Period::Day,
            "week" => Period::Week,
            "month" => Period::Month,
            "year" => Period::Year,
            _ => return None,
        })
    }
}

/// Where a stretch of a graph line comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    Raw,
    #[serde(rename = "5m")]
    FiveMin,
    #[serde(rename = "1h")]
    Hour,
}

/// One entity's readings in a window.
#[derive(Debug, Clone, Default)]
pub struct EntityHistory {
    pub entity_id: String,
    /// The reading in force at the window's start (stamped with the start), then every change.
    pub samples: Vec<Sample>,
    /// The attributes in force at the start, then every change. Empty unless asked for.
    pub attrs: Vec<Attrs>,
}

/// A statistics row with its period's end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatRow {
    pub start: Ms,
    pub end: Ms,
    pub stat: Stat,
}

/// A line for a graph.
#[derive(Debug, Clone, Serialize)]
pub struct GraphLine {
    pub entity_id: String,
    pub name: Option<String>,
    pub unit: Option<String>,
    pub numeric: bool,
    /// Numbers: `[t, value, min, max]`; min and max differ where the point stands for a period.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<[f64; 4]>,
    /// Text states: `[t, state]`, each a change.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<(Ms, String)>,
    /// Where each stretch comes from: `[from, resolution]`.
    pub resolution: Vec<(Ms, Resolution)>,
    /// Readings in the window before thinning.
    pub readings: usize,
}

/// What is in memory for some series, taken under the lock.
struct Live {
    batch: Option<Arc<Batch>>,
    samples: HashMap<u32, Vec<Sample>>,
    attrs: HashMap<u32, Vec<Attrs>>,
    st5: HashMap<u32, Vec<Stat>>,
    st1h: HashMap<u32, Vec<Stat>>,
}

impl History {
    fn ids(&self, entity_ids: &[String]) -> Vec<(String, u32)> {
        let inner = self.inner.lock();
        let mut seen = HashSet::new();
        entity_ids
            .iter()
            .filter(|e| seen.insert(e.as_str()))
            .filter_map(|e| Some((e.clone(), *inner.by_entity.get(e)?)))
            .collect()
    }

    fn live(&self, ids: &HashSet<u32>) -> Live {
        let inner = self.inner.lock();
        let mut l = Live {
            batch: inner.in_flight.clone(),
            samples: HashMap::new(),
            attrs: HashMap::new(),
            st5: HashMap::new(),
            st1h: HashMap::new(),
        };
        for id in ids {
            let Some(s) = inner.series.get(*id as usize) else {
                continue;
            };
            let mut v = s.buf.clone();
            v.extend(s.pending.clone());
            l.samples.insert(*id, v);
            l.attrs.insert(*id, s.attrs.clone());
            l.st5.insert(*id, s.st5.clone());
            l.st1h.insert(*id, s.st1h.clone());
        }
        l
    }

    /// Readings of some entities between `start` and `end` (HA's `get_significant_states`): per
    /// entity, the state in force at `start` (when `include_start`), then each change in
    /// `(start, end)`. Blocking: reads files.
    pub fn history(
        &self,
        entity_ids: &[String],
        start: Ms,
        end: Ms,
        include_start: bool,
        with_attrs: bool,
    ) -> Vec<EntityHistory> {
        let ids = self.ids(entity_ids);
        let set: HashSet<u32> = ids.iter().map(|(_, id)| *id).collect();
        if set.is_empty() {
            return Vec::new();
        }
        let live = self.live(&set);
        let mut samples = self.collect_samples(&set, &live, start, end, include_start);
        let mut attrs = if with_attrs {
            self.collect_attrs(&set, &live, start, end)
        } else {
            HashMap::new()
        };
        ids.into_iter()
            .map(|(entity_id, id)| {
                let all = samples.remove(&id).unwrap_or_default();
                let mut out = Vec::new();
                if include_start && let Some(s0) = all.iter().rev().find(|s| s.ts <= start) {
                    out.push(Sample {
                        ts: start,
                        val: s0.val.clone(),
                    });
                }
                out.extend(all.into_iter().filter(|s| s.ts > start && s.ts < end));
                let a = attrs.remove(&id).unwrap_or_default();
                let mut a_out = Vec::new();
                if let Some(a0) = a.iter().rev().find(|x| x.ts <= start) {
                    a_out.push(Attrs {
                        ts: start,
                        json: a0.json.clone(),
                    });
                }
                a_out.extend(a.into_iter().filter(|x| x.ts > start && x.ts < end));
                EntityHistory {
                    entity_id,
                    samples: out,
                    attrs: a_out,
                }
            })
            .collect()
    }

    /// Every reading of the series from files and memory overlapping `[start, end]`, sorted, and
    /// (with `include_start`) at least the newest one at or before `start`.
    fn collect_samples(
        &self,
        set: &HashSet<u32>,
        live: &Live,
        start: Ms,
        end: Ms,
        include_start: bool,
    ) -> HashMap<u32, Vec<Sample>> {
        let mut out: HashMap<u32, Vec<Sample>> = HashMap::new();
        let files = self.store.files(Tier::Raw);
        for f in files.iter().filter(|f| f.end > start && f.start <= end) {
            for e in self
                .store
                .read(&f.path, Kind::Samples, Some(set), start, end)
            {
                if let Entry::Samples(id, v) = e {
                    out.entry(id).or_default().extend(v);
                }
            }
        }
        if let Some(b) = &live.batch {
            for (id, v) in b.samples.iter().filter(|(id, _)| set.contains(id)) {
                out.entry(*id).or_default().extend(v.iter().cloned());
            }
        }
        for (id, v) in &live.samples {
            out.entry(*id).or_default().extend(v.iter().cloned());
        }
        for v in out.values_mut() {
            v.sort_by_key(|s| s.ts);
            v.dedup_by(|b, a| a.ts == b.ts && a.val == b.val);
        }
        if include_start {
            let missing: HashSet<u32> = set
                .iter()
                .copied()
                .filter(|id| {
                    !out.get(id)
                        .is_some_and(|v| v.first().is_some_and(|s| s.ts <= start))
                })
                .collect();
            if !missing.is_empty() {
                for (id, s) in self.last_samples_before(&missing, start) {
                    out.entry(id).or_default().insert(0, s);
                }
            }
        }
        out
    }

    /// The newest reading at or before `before` for each series, looking back through older
    /// files (one block per series and file once sealed).
    fn last_samples_before(&self, set: &HashSet<u32>, before: Ms) -> Vec<(u32, Sample)> {
        let mut want = set.clone();
        let mut out = Vec::new();
        for f in self
            .store
            .files(Tier::Raw)
            .iter()
            .rev()
            .filter(|f| f.start <= before)
        {
            if want.is_empty() {
                break;
            }
            let mut found: HashMap<u32, Sample> = HashMap::new();
            for e in self
                .store
                .last_before(&f.path, Kind::Samples, &want, before)
            {
                if let Entry::Samples(id, v) = e
                    && let Some(s) = v
                        .into_iter()
                        .filter(|s| s.ts <= before)
                        .max_by_key(|s| s.ts)
                    && found.get(&id).is_none_or(|old| old.ts < s.ts)
                {
                    found.insert(id, s);
                }
            }
            for (id, s) in found {
                want.remove(&id);
                out.push((id, s));
            }
        }
        out
    }

    fn collect_attrs(
        &self,
        set: &HashSet<u32>,
        live: &Live,
        start: Ms,
        end: Ms,
    ) -> HashMap<u32, Vec<Attrs>> {
        let mut out: HashMap<u32, Vec<Attrs>> = HashMap::new();
        let files = self.store.files(Tier::Raw);
        for f in files.iter().filter(|f| f.end > start && f.start <= end) {
            for e in self.store.read(&f.path, Kind::Attrs, Some(set), start, end) {
                if let Entry::Attrs(id, v) = e {
                    out.entry(id).or_default().extend(v);
                }
            }
        }
        if let Some(b) = &live.batch {
            for (id, v) in b.attrs.iter().filter(|(id, _)| set.contains(id)) {
                out.entry(*id).or_default().extend(v.iter().cloned());
            }
        }
        for (id, v) in &live.attrs {
            out.entry(*id).or_default().extend(v.iter().cloned());
        }
        for v in out.values_mut() {
            v.sort_by_key(|a| a.ts);
        }
        // The attributes in force at the start, from older files.
        let missing: HashSet<u32> = set
            .iter()
            .copied()
            .filter(|id| {
                !out.get(id)
                    .is_some_and(|v| v.first().is_some_and(|a| a.ts <= start))
            })
            .collect();
        let mut want = missing;
        for f in files.iter().rev().filter(|f| f.start <= start) {
            if want.is_empty() {
                break;
            }
            let mut found: HashMap<u32, Attrs> = HashMap::new();
            for e in self.store.last_before(&f.path, Kind::Attrs, &want, start) {
                if let Entry::Attrs(id, v) = e
                    && let Some(a) = v.into_iter().filter(|a| a.ts <= start).max_by_key(|a| a.ts)
                    && found.get(&id).is_none_or(|old| old.ts < a.ts)
                {
                    found.insert(id, a);
                }
            }
            for (id, a) in found {
                want.remove(&id);
                out.entry(id).or_default().insert(0, a);
            }
        }
        out
    }

    fn stats_of(
        &self,
        tier: Tier,
        set: &HashSet<u32>,
        start: Ms,
        end: Ms,
    ) -> HashMap<u32, Vec<Stat>> {
        let live = self.live(set);
        let mut out: HashMap<u32, Vec<Stat>> = HashMap::new();
        for f in self
            .store
            .files(tier)
            .iter()
            .filter(|f| f.end > start && f.start < end)
        {
            for e in self.store.read(&f.path, Kind::Stats, Some(set), start, end) {
                if let Entry::Stats(id, v) = e {
                    out.entry(id).or_default().extend(v);
                }
            }
        }
        let (batch, mem) = match tier {
            Tier::FiveMin => (live.batch.as_ref().map(|b| &b.st5), &live.st5),
            _ => (live.batch.as_ref().map(|b| &b.st1h), &live.st1h),
        };
        for (id, v) in batch
            .into_iter()
            .flatten()
            .filter(|(id, _)| set.contains(id))
        {
            out.entry(*id).or_default().extend(v.iter().copied());
        }
        for (id, v) in mem {
            out.entry(*id).or_default().extend(v.iter().copied());
        }
        for v in out.values_mut() {
            v.retain(|s| s.start >= start && s.start < end);
            v.sort_by_key(|s| s.start);
            // The newest record of a period wins.
            v.reverse();
            v.dedup_by_key(|s| s.start);
            v.reverse();
        }
        out
    }

    /// HA's statistics: per entity, one row per period in `[start, end)` with data. Days, weeks
    /// (from Monday), months and years follow the time zone `tz`. Blocking.
    pub fn statistics(
        &self,
        entity_ids: &[String],
        start: Ms,
        end: Ms,
        period: Period,
        tz: &str,
    ) -> Vec<(String, Vec<StatRow>)> {
        let ids = self.ids(entity_ids);
        let set: HashSet<u32> = ids.iter().map(|(_, id)| *id).collect();
        if set.is_empty() {
            return Vec::new();
        }
        let tier = if period == Period::FiveMin {
            Tier::FiveMin
        } else {
            Tier::Hour
        };
        let mut stats = self.stats_of(tier, &set, start, end);
        let tz = jiff::tz::TimeZone::get(tz).unwrap_or(jiff::tz::TimeZone::UTC);
        ids.into_iter()
            .filter_map(|(e, id)| {
                let v = stats.remove(&id).filter(|v| !v.is_empty())?;
                let rows = match period {
                    Period::FiveMin => rows(v, FIVE_MIN),
                    Period::Hour => rows(v, HOUR),
                    p => group(&v, p, &tz),
                };
                Some((e, rows))
            })
            .collect()
    }

    /// The newest statistics record before `before`, of the tier `period` reads: the base for
    /// HA's `change`.
    pub fn stat_before(&self, entity_id: &str, period: Period, before: Ms) -> Option<Stat> {
        let (_, id) = self.ids(&[entity_id.to_string()]).pop()?;
        let tier = if period == Period::FiveMin {
            Tier::FiveMin
        } else {
            Tier::Hour
        };
        let set: HashSet<u32> = [id].into();
        // Memory first, then files from the newest.
        let mem = self.stats_of(tier, &set, before - 2 * HOUR, before);
        if let Some(s) = mem.get(&id).and_then(|v| v.last()) {
            return Some(*s);
        }
        for f in self
            .store
            .files(tier)
            .iter()
            .rev()
            .filter(|f| f.start < before)
        {
            let best = self
                .store
                .read(&f.path, Kind::Stats, Some(&set), Ms::MIN, before)
                .into_iter()
                .filter_map(|e| match e {
                    Entry::Stats(_, v) => v
                        .into_iter()
                        .filter(|s| s.start < before)
                        .max_by_key(|s| s.start),
                    _ => None,
                })
                .max_by_key(|s| s.start);
            if best.is_some() {
                return best;
            }
        }
        None
    }

    /// A line for a graph of `[start, end]` with at most about `max_points` points: raw
    /// readings when they fit (thinned as configured), else 5-minute or hourly statistics, whose
    /// points carry the period's min and max. Where raw readings are gone, statistics fill in.
    ///
    /// `hold_to`: carry the newest value on to this time, as a value holds until the next
    /// reading. Give it for an entity that still exists, so a sensor that hasn't changed still
    /// draws a line; leave it out for one that is gone, whose line ends at its last reading.
    pub fn graph(
        &self,
        entity_id: &str,
        start: Ms,
        end: Ms,
        max_points: Option<usize>,
        hold_to: Option<Ms>,
    ) -> Option<GraphLine> {
        let meta: Meta = self.meta(entity_id)?;
        let max_points = max_points.unwrap_or(self.config.max_points).max(10);
        let mut line = GraphLine {
            entity_id: entity_id.to_string(),
            name: meta.name.clone(),
            unit: meta.unit.clone(),
            numeric: meta.numeric,
            points: Vec::new(),
            states: Vec::new(),
            resolution: Vec::new(),
            readings: 0,
        };
        let raw = self
            .history(&[entity_id.to_string()], start, end, true, false)
            .pop()
            .map(|h| h.samples)
            .unwrap_or_default();
        line.readings = raw.len();
        if !meta.numeric {
            line.resolution.push((start, Resolution::Raw));
            let mut prev: Option<&Val> = None;
            for s in &raw {
                if prev != Some(&s.val) {
                    line.states.push((s.ts, s.val.to_state()));
                }
                prev = Some(&s.val);
            }
            return Some(line);
        }
        let span = (end - start).max(1);
        let id = self
            .ids(&[entity_id.to_string()])
            .first()
            .map(|(_, id)| *id)?;
        // Where this entity's raw readings begin: others may be kept longer.
        let raw_from = self
            .store
            .files(Tier::Raw)
            .iter()
            .find(|f| self.store.series_in(&f.path).contains(&id))
            .map_or_else(|| raw.first().map_or(Ms::MAX, |s| s.ts), |f| f.start);
        let five_from = self
            .store
            .files(Tier::FiveMin)
            .first()
            .map_or(Ms::MIN, |f| f.start);
        let max = max_points as i64;
        // Raw readings while 5-minute statistics would be sparser than the screen allows; else
        // the finest statistics, merged until they fit. Statistics also fill in where raw
        // readings are gone (and hourly ones where 5-minute ones are gone too).
        let stats_tier = if start < five_from || span / HOUR >= max {
            Tier::Hour
        } else {
            Tier::FiveMin
        };
        let (tier, upto) = if span / FIVE_MIN >= max {
            (Some(stats_tier), end)
        } else if start < raw_from {
            (Some(stats_tier), raw_from.min(end))
        } else {
            (None, start)
        };
        let mut stat_end = start;
        if let Some(tier) = tier {
            let set: HashSet<u32> = [id].into();
            let (len, res) = match tier {
                Tier::Hour => (HOUR, Resolution::Hour),
                _ => (FIVE_MIN, Resolution::FiveMin),
            };
            let stats = self
                .stats_of(tier, &set, start - len, upto)
                .into_values()
                .next()
                .unwrap_or_default();
            if !stats.is_empty() {
                line.resolution.push((start, res));
            }
            let mut pts = Vec::with_capacity(stats.len());
            for s in &stats {
                if let Some(v) = s.mean.or(s.state) {
                    // A period's point sits at its middle, its band spans its min and max.
                    let t = (s.start + len / 2).max(start);
                    pts.push([t as f64, v, s.min.unwrap_or(v), s.max.unwrap_or(v)]);
                    stat_end = stat_end.max(s.start + len);
                }
            }
            let share = (upto - start) as f64 / span as f64;
            line.points = buckets(pts, ((max_points as f64 * share).ceil() as usize).max(2));
        }
        let tail: Vec<(Ms, f64)> = raw
            .iter()
            .filter(|s| s.ts >= stat_end)
            .filter_map(|s| Some((s.ts, s.val.num()?)))
            .collect();
        if !tail.is_empty() {
            line.resolution.push((tail[0].0, Resolution::Raw));
            let room = max_points.saturating_sub(line.points.len()).max(10);
            let thinned = match self.config.downsample {
                Downsample::Lttb => downsample::lttb(&tail, room),
                Downsample::Minmax => downsample::minmax(&tail, room),
                Downsample::None => tail,
            };
            line.points
                .extend(thinned.into_iter().map(|(t, v)| [t as f64, v, v, v]));
        }
        // Not past a reading that ended the value, such as "unavailable".
        let last_num = raw.last().and_then(|s| s.val.num());
        if let (Some(hold_to), Some(v), Some(last)) = (
            hold_to.map(|t| t.min(end)),
            last_num,
            line.points.last().copied(),
        ) && (last[0] as Ms) < hold_to
        {
            line.points.push([hold_to as f64, v, v, v]);
        }
        Some(line)
    }
}

/// Merge neighbouring points until at most `max` are left: the mean of the values, the lowest
/// min and the highest max, at the middle.
fn buckets(points: Vec<[f64; 4]>, max: usize) -> Vec<[f64; 4]> {
    if points.len() <= max {
        return points;
    }
    let per = points.len().div_ceil(max);
    points
        .chunks(per)
        .map(|c| {
            let n = c.len() as f64;
            let t = (c[0][0] + c[c.len() - 1][0]) / 2.0;
            let v = c.iter().map(|p| p[1]).sum::<f64>() / n;
            let lo = c.iter().map(|p| p[2]).fold(f64::INFINITY, f64::min);
            let hi = c.iter().map(|p| p[3]).fold(f64::NEG_INFINITY, f64::max);
            [t, v, lo, hi]
        })
        .collect()
}

fn rows(v: Vec<Stat>, len: Ms) -> Vec<StatRow> {
    v.into_iter()
        .map(|stat| StatRow {
            start: stat.start,
            end: stat.start + len,
            stat,
        })
        .collect()
}

/// Hourly records grouped into local days, weeks, months or years: the mean of the means, the
/// lowest min, the highest max, and the last state and sum.
fn group(v: &[Stat], period: Period, tz: &jiff::tz::TimeZone) -> Vec<StatRow> {
    let mut out: Vec<(Ms, Ms, Vec<Stat>)> = Vec::new();
    for s in v {
        let Some((a, b)) = local_period(s.start, period, tz) else {
            continue;
        };
        match out.last_mut() {
            Some((start, _, list)) if *start == a => list.push(*s),
            _ => out.push((a, b, vec![*s])),
        }
    }
    out.into_iter()
        .map(|(start, end, list)| {
            let means: Vec<f64> = list.iter().filter_map(|s| s.mean).collect();
            let fold = |f: fn(&Stat) -> Option<f64>, pick: fn(f64, f64) -> f64| {
                list.iter().filter_map(f).reduce(pick)
            };
            StatRow {
                start,
                end,
                stat: Stat {
                    start,
                    mean: (!means.is_empty()).then(|| {
                        crate::model::tidy(means.iter().sum::<f64>() / means.len() as f64, 4)
                    }),
                    min: fold(|s| s.min, f64::min),
                    max: fold(|s| s.max, f64::max),
                    state: list.iter().rev().find_map(|s| s.state),
                    sum: list.iter().rev().find_map(|s| s.sum),
                },
            }
        })
        .collect()
}

/// The local day, week, month or year a time falls in: `[start, end)` in ms.
pub fn local_period(ts: Ms, period: Period, tz: &jiff::tz::TimeZone) -> Option<(Ms, Ms)> {
    use jiff::civil::Weekday;
    let z = jiff::Timestamp::from_millisecond(ts)
        .ok()?
        .to_zoned(tz.clone());
    let d = z.date();
    let (first, next) = match period {
        Period::Day => (d, d.tomorrow().ok()?),
        Period::Week => {
            let back = i64::from(d.weekday().since(Weekday::Monday));
            let mon = d.checked_sub(jiff::Span::new().days(back)).ok()?;
            (mon, mon.checked_add(jiff::Span::new().days(7)).ok()?)
        }
        Period::Month => {
            let f = d.first_of_month();
            (f, f.checked_add(jiff::Span::new().months(1)).ok()?)
        }
        Period::Year => {
            let f = d.first_of_year();
            (f, f.checked_add(jiff::Span::new().years(1)).ok()?)
        }
        Period::FiveMin | Period::Hour => return None,
    };
    let ms = |d: jiff::civil::Date| Some(d.to_zoned(tz.clone()).ok()?.timestamp().as_millisecond());
    Some((ms(first)?, ms(next)?))
}
