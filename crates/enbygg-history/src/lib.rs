//! enbygg's history: every state change, compressed, with downsampling and a size budget.
//!
//! - Readings are kept in memory and written every `flush` (a minute by default) as one
//!   checksummed block per file. A power cut loses at most that much.
//! - Numbers cost about 2–3 bytes a reading; text states point into a small table per block.
//! - 5-minute and hourly statistics are computed as readings arrive: time-weighted mean, min
//!   and max for measurements, HA's `state` and `sum` for meters.
//! - Old data gets coarser instead of disappearing: raw readings for `keep_raw`, 5-minute
//!   statistics for `keep_5min`, hourly ones for `keep_hourly`. A size budget comes first: when
//!   history outgrows it, the oldest raw days go, then the oldest 5-minute months, then hours.
//!
//! [`History`] answers HA's history and statistics queries (`enbygg-ha-api` speaks the
//! protocol) and enbygg's own graph queries, thinned to what a screen can show.

pub mod codec;
pub mod config;
pub mod downsample;
pub mod model;
pub mod query;
pub mod stats;
pub mod store;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use enbygg_core::bus::{EVENT_ENTITY_REGISTRY_UPDATED, EVENT_STATE_CHANGED, EventData};
use enbygg_core::{Hass, State};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use config::{Downsample, HistoryConfig, Keep};
pub use model::{Attrs, Ms, Sample, Stat, Val};
pub use query::{EntityHistory, GraphLine, Period, Resolution};
pub use stats::Class;

use codec::Kind;
use config::Rule;
use model::{FIVE_MIN, HOUR};
use stats::{Acc, Meter};
use store::{Store, Tier};

/// What enbygg knows about an entity's readings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub entity_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_class: Option<String>,
    /// Whether its last reading was a number.
    #[serde(default)]
    pub numeric: bool,
}

impl Meta {
    pub fn class(&self) -> Class {
        Class::from_attr(self.state_class.as_deref())
    }
}

struct Series {
    id: u32,
    meta: Meta,
    rule: Rule,
    buf: Vec<Sample>,
    attrs: Vec<Attrs>,
    last_attrs: Option<Arc<str>>,
    /// The attributes `last_attrs` was made from, to skip serialising when nothing changed.
    last_attr_map: Option<Arc<enbygg_core::Attributes>>,
    last_val: Option<Val>,
    last_recorded: Ms,
    /// The newest reading held back by `min_interval`.
    pending: Option<Sample>,
    /// The number in force, for the statistics.
    held: Option<f64>,
    acc5: Acc,
    acc1h: Acc,
    meter: Meter,
    st5: Vec<Stat>,
    st1h: Vec<Stat>,
    /// Statistics periods before these are on disk already.
    written5: Ms,
    written1h: Ms,
}

/// What one flush writes. Queries read it while it is being written.
#[derive(Default)]
struct Batch {
    samples: Vec<(u32, Vec<Sample>)>,
    attrs: Vec<(u32, Vec<Attrs>)>,
    st5: Vec<(u32, Vec<Stat>)>,
    st1h: Vec<(u32, Vec<Stat>)>,
}

impl Batch {
    fn is_empty(&self) -> bool {
        self.samples.is_empty()
            && self.attrs.is_empty()
            && self.st5.is_empty()
            && self.st1h.is_empty()
    }
}

struct Inner {
    series: Vec<Series>,
    by_entity: HashMap<String, u32>,
    meta_dirty: bool,
    in_flight: Option<Arc<Batch>>,
    last_maintenance: Ms,
}

/// The saved part of a series' running state (`state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    meter: Meter,
    #[serde(default)]
    written5: Ms,
    #[serde(default)]
    written1h: Ms,
}

pub struct History {
    config: HistoryConfig,
    store: Store,
    inner: Mutex<Inner>,
    /// One flush at a time.
    flushing: Mutex<()>,
}

/// Storage use, for the UI.
#[derive(Debug, Clone, Serialize)]
pub struct Usage {
    pub budget_bytes: u64,
    pub tiers: Vec<TierUsage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TierUsage {
    pub tier: &'static str,
    pub bytes: u64,
    pub files: usize,
    /// The oldest data kept, ms.
    pub oldest: Option<Ms>,
}

fn now_ms() -> Ms {
    enbygg_core::Timestamp::now().as_millis()
}

fn write_json(path: &Path, v: &impl Serialize) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_vec(v).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

impl History {
    /// Open (or create) the history in `dir`.
    pub fn open(dir: &Path, config: HistoryConfig) -> std::io::Result<Self> {
        Self::open_at(dir, config, now_ms())
    }

    pub fn open_at(dir: &Path, config: HistoryConfig, now: Ms) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let store = Store::new(dir);
        store.repair();
        let metas: Vec<Meta> = std::fs::read(dir.join("series.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| serde_json::from_value(v.get("series")?.clone()).ok())
            .unwrap_or_default();
        let saved: HashMap<u32, Saved> = std::fs::read(dir.join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut inner = Inner {
            series: Vec::new(),
            by_entity: HashMap::new(),
            meta_dirty: false,
            in_flight: None,
            last_maintenance: 0,
        };
        for meta in metas {
            let id = inner.series.len() as u32;
            let rule = config.rule(&meta.entity_id);
            let s = saved.get(&id).cloned().unwrap_or_default();
            inner.by_entity.insert(meta.entity_id.clone(), id);
            inner.series.push(Series::new(id, meta, rule, now, s));
        }
        let h = Self {
            config,
            store,
            inner: Mutex::new(inner),
            flushing: Mutex::new(()),
        };
        h.replay(now);
        Ok(h)
    }

    pub fn config(&self) -> &HistoryConfig {
        &self.config
    }

    pub fn dir(&self) -> &Path {
        self.store.root()
    }

    /// Rebuild this hour's statistics from today's readings on disk, after a restart.
    fn replay(&self, now: Ms) {
        let hour = now.div_euclid(HOUR) * HOUR;
        let path = self
            .store
            .root()
            .join("raw")
            .join(Tier::Raw.file_name(hour));
        if !path.exists() {
            return;
        }
        let entries = self.store.read(&path, Kind::Samples, None, hour, now);
        let mut inner = self.inner.lock();
        let mut by_series: HashMap<u32, Vec<Sample>> = HashMap::new();
        for e in entries {
            if let store::Entry::Samples(id, v) = e {
                by_series.entry(id).or_default().extend(v);
            }
        }
        for (id, mut v) in by_series {
            let Some(s) = inner.series.get_mut(id as usize) else {
                continue;
            };
            v.sort_by_key(|x| x.ts);
            s.acc5 = Acc::new(FIVE_MIN, hour);
            s.acc1h = Acc::new(HOUR, hour);
            for x in v.iter().filter(|x| x.ts >= hour) {
                s.stat_value(x.ts, x.val.num(), false);
            }
            if let Some(last) = v.last() {
                s.last_val = Some(last.val.clone());
                s.last_recorded = last.ts;
            }
            // Nobody knows what happened while enbygg was down.
            s.held = None;
        }
    }

    /// Record a state. `state_changed` events call this; tests can too.
    pub fn record(&self, state: &State) {
        let entity_id = state.entity_id.as_str();
        let mut inner = self.inner.lock();
        let id = match inner.by_entity.get(entity_id) {
            Some(id) => *id,
            None => {
                let rule = self.config.rule(entity_id);
                if !rule.record {
                    return;
                }
                let id = inner.series.len() as u32;
                let meta = Meta {
                    entity_id: entity_id.to_string(),
                    ..Meta::default()
                };
                let ts = state.last_updated.as_millis();
                inner
                    .series
                    .push(Series::new(id, meta, rule, ts, Saved::default()));
                inner.by_entity.insert(entity_id.to_string(), id);
                inner.meta_dirty = true;
                id
            }
        };
        let s = &mut inner.series[id as usize];
        if !s.rule.record {
            return;
        }
        let changed_meta = s.observe(state);
        if changed_meta {
            inner.meta_dirty = true;
        }
    }

    /// Write what is in memory to disk; then seal closed files and apply retention and the
    /// budget (at most every 10 minutes). Blocking: call it off the async runtime.
    pub fn flush(&self) {
        self.flush_at(now_ms());
    }

    pub fn flush_at(&self, now: Ms) {
        let _one = self.flushing.lock();
        let (batch, metas, saved) = {
            let mut inner = self.inner.lock();
            let mut batch = Batch::default();
            for s in &mut inner.series {
                s.tick(now);
                if !s.buf.is_empty() {
                    batch.samples.push((s.id, std::mem::take(&mut s.buf)));
                }
                if !s.attrs.is_empty() {
                    batch.attrs.push((s.id, std::mem::take(&mut s.attrs)));
                }
                if !s.st5.is_empty() {
                    let v = std::mem::take(&mut s.st5);
                    s.written5 = v.last().map_or(s.written5, |x| x.start + FIVE_MIN);
                    batch.st5.push((s.id, v));
                }
                if !s.st1h.is_empty() {
                    let v = std::mem::take(&mut s.st1h);
                    s.written1h = v.last().map_or(s.written1h, |x| x.start + HOUR);
                    batch.st1h.push((s.id, v));
                }
            }
            let metas = std::mem::take(&mut inner.meta_dirty).then(|| {
                inner
                    .series
                    .iter()
                    .map(|s| s.meta.clone())
                    .collect::<Vec<_>>()
            });
            let saved: HashMap<u32, Saved> = inner
                .series
                .iter()
                .filter(|s| s.meter.last.is_some() || s.written5 > 0)
                .map(|s| {
                    (
                        s.id,
                        Saved {
                            meter: s.meter.clone(),
                            written5: s.written5,
                            written1h: s.written1h,
                        },
                    )
                })
                .collect();
            let batch = Arc::new(batch);
            inner.in_flight = Some(batch.clone());
            (batch, metas, saved)
        };
        let root = self.store.root().to_path_buf();
        if let Some(m) = &metas
            && let Err(e) = write_json(
                &root.join("series.json"),
                &serde_json::json!({"version": 1, "series": m}),
            )
        {
            tracing::error!("history: writing series.json: {e}");
        }
        if !batch.is_empty() {
            if let Err(e) = self.write_batch(&batch) {
                tracing::error!("history: writing to {}: {e}", root.display());
            }
            if let Err(e) = write_json(&root.join("state.json"), &saved) {
                tracing::error!("history: writing state.json: {e}");
            }
        }
        self.inner.lock().in_flight = None;
        let due = {
            let mut inner = self.inner.lock();
            let due = now - inner.last_maintenance >= 10 * model::MINUTE;
            if due {
                inner.last_maintenance = now;
            }
            due
        };
        if due {
            self.maintain(now);
        }
    }

    fn write_batch(&self, b: &Batch) -> std::io::Result<()> {
        // Everything goes to the file of its time (UTC day, month or year): a flush across
        // midnight writes to two files.
        let mut files: BTreeMap<(Tier, String), FileBlocks> = BTreeMap::new();
        let mut add =
            |tier: Tier, name: String, kind: Kind, first: Ms, last: Ms, bytes: Vec<u8>| {
                let f = files
                    .entry((tier, name))
                    .or_insert_with(|| FileBlocks::new(first));
                f.add(kind, first, last, bytes);
            };
        for (id, v) in &b.samples {
            for (name, part) in split_by_file(Tier::Raw, v, |x| x.ts) {
                let mut bytes = Vec::new();
                model::put_samples(&mut bytes, *id, &part);
                add(
                    Tier::Raw,
                    name,
                    Kind::Samples,
                    part[0].ts,
                    part[part.len() - 1].ts,
                    bytes,
                );
            }
        }
        for (id, v) in &b.attrs {
            for (name, part) in split_by_file(Tier::Raw, v, |x| x.ts) {
                let mut bytes = Vec::new();
                model::put_attrs(&mut bytes, *id, &part);
                add(
                    Tier::Raw,
                    name,
                    Kind::Attrs,
                    part[0].ts,
                    part[part.len() - 1].ts,
                    bytes,
                );
            }
        }
        for (tier, list) in [(Tier::FiveMin, &b.st5), (Tier::Hour, &b.st1h)] {
            for (id, v) in list {
                for (name, part) in split_by_file(tier, v, |x| x.start) {
                    let mut bytes = Vec::new();
                    model::put_stats(&mut bytes, *id, &part);
                    add(
                        tier,
                        name,
                        Kind::Stats,
                        part[0].start,
                        part[part.len() - 1].start,
                        bytes,
                    );
                }
            }
        }
        for ((tier, _), f) in files {
            let mut bytes = Vec::new();
            for (kind, (first, last, entries)) in &f.kinds {
                bytes.extend(store::multi_block(*kind, *first, *last, entries));
            }
            self.store.append(tier, f.ts, &bytes)?;
        }
        Ok(())
    }

    /// Seal closed files, then apply the retention times and the budget.
    pub fn maintain(&self, now: Ms) {
        let rules: HashMap<u32, Rule> = {
            let inner = self.inner.lock();
            inner.series.iter().map(|s| (s.id, s.rule)).collect()
        };
        for tier in Tier::ALL {
            for f in self.store.files(tier) {
                if f.end > now || self.store.is_sealed(&f.path) {
                    continue;
                }
                match self.store.seal(&f.path, &|_| true) {
                    Ok(n) => tracing::debug!("history: sealed {} ({n} bytes)", f.path.display()),
                    Err(e) => tracing::warn!("history: sealing {}: {e}", f.path.display()),
                }
            }
        }
        // Raw readings: per entity, as its rule says.
        for f in self.store.files(Tier::Raw) {
            if f.end > now {
                continue;
            }
            let expired = |id: u32| {
                rules
                    .get(&id)
                    .map_or(self.config.keep_raw, |r| r.keep_raw)
                    .expired(f.end, now)
            };
            let series = self.store.series_in(&f.path);
            if series.iter().any(|id| expired(*id)) {
                let keep = |id: u32| !expired(id);
                match self.store.seal(&f.path, &keep) {
                    Ok(0) => tracing::info!(
                        "history: raw readings of {} are past keep_raw; removed",
                        f.name
                    ),
                    Ok(_) => tracing::info!(
                        "history: raw readings of {} thinned to the entities kept longer",
                        f.name
                    ),
                    Err(e) => tracing::warn!("history: {}: {e}", f.path.display()),
                }
            }
        }
        for (tier, keep) in [
            (Tier::FiveMin, self.config.keep_5min),
            (Tier::Hour, self.config.keep_hourly),
        ] {
            for f in self.store.files(tier) {
                if keep.expired(f.end, now) {
                    let _ = self.store.delete(&f.path);
                    tracing::info!("history: removed {} statistics of {}", tier.dir(), f.name);
                }
            }
        }
        // The budget: the oldest detail goes first. The current files stay.
        let budget = self.config.budget_bytes();
        let mut total = self.store.total_size();
        if total <= budget {
            return;
        }
        for tier in Tier::ALL {
            for f in self.store.files(tier) {
                if total <= budget {
                    return;
                }
                if f.end > now {
                    continue;
                }
                if self.store.delete(&f.path).is_ok() {
                    total = total.saturating_sub(f.size);
                    tracing::warn!(
                        "history: over the {} MB budget; removed the {} data of {}",
                        self.config.budget_mb,
                        tier.dir(),
                        f.name.trim_end_matches(".seg")
                    );
                }
            }
        }
    }

    pub fn usage(&self) -> Usage {
        let tiers = Tier::ALL
            .iter()
            .map(|t| {
                let files = self.store.files(*t);
                TierUsage {
                    tier: t.dir(),
                    bytes: files.iter().map(|f| f.size).sum(),
                    files: files.len(),
                    oldest: files
                        .first()
                        .map(|f| self.store.first_ts(&f.path).unwrap_or(f.start)),
                }
            })
            .collect();
        Usage {
            budget_bytes: self.config.budget_bytes(),
            tiers,
        }
    }

    /// Every recorded entity.
    pub fn entities(&self) -> Vec<Meta> {
        self.inner
            .lock()
            .series
            .iter()
            .map(|s| s.meta.clone())
            .collect()
    }

    /// An entity got a new id: its history goes with it. History that a deleted entity left
    /// under the new id stays on disk under `<new id>~<time>`, out of the way.
    pub fn rename(&self, old: &str, new: &str) {
        let mut inner = self.inner.lock();
        let Some(id) = inner.by_entity.remove(old) else {
            return;
        };
        if let Some(prev) = inner.by_entity.remove(new) {
            let retired = format!("{new}~{}", now_ms());
            if let Some(s) = inner.series.get_mut(prev as usize) {
                s.meta.entity_id = retired.clone();
            }
            inner.by_entity.insert(retired, prev);
        }
        let rule = self.config.rule(new);
        if let Some(s) = inner.series.get_mut(id as usize) {
            s.meta.entity_id = new.to_string();
            s.rule = rule;
        }
        inner.by_entity.insert(new.to_string(), id);
        inner.meta_dirty = true;
    }

    pub fn meta(&self, entity_id: &str) -> Option<Meta> {
        let inner = self.inner.lock();
        let id = inner.by_entity.get(entity_id)?;
        inner.series.get(*id as usize).map(|s| s.meta.clone())
    }
}

/// One kind's part of a flush: its first and last time, and its encoded entries.
type KindBlock = (Ms, Ms, Vec<Vec<u8>>);

/// The blocks one flush appends to one file: per kind, its time range and entries.
struct FileBlocks {
    ts: Ms,
    kinds: Vec<(Kind, KindBlock)>,
}

impl FileBlocks {
    fn new(ts: Ms) -> Self {
        Self {
            ts,
            kinds: Vec::new(),
        }
    }

    fn add(&mut self, kind: Kind, first: Ms, last: Ms, bytes: Vec<u8>) {
        match self.kinds.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, (f, l, e))) => {
                *f = (*f).min(first);
                *l = (*l).max(last);
                e.push(bytes);
            }
            None => self.kinds.push((kind, (first, last, vec![bytes]))),
        }
    }
}

/// Split items in time order into runs that belong to one file each.
fn split_by_file<T: Clone>(
    tier: Tier,
    items: &[T],
    ts: impl Fn(&T) -> Ms,
) -> Vec<(String, Vec<T>)> {
    let mut out: Vec<(String, Vec<T>)> = Vec::new();
    for x in items {
        let name = tier.file_name(ts(x));
        match out.last_mut() {
            Some((n, v)) if *n == name => v.push(x.clone()),
            _ => out.push((name, vec![x.clone()])),
        }
    }
    out
}

impl Series {
    fn new(id: u32, meta: Meta, rule: Rule, now: Ms, saved: Saved) -> Self {
        Self {
            id,
            meta,
            rule,
            buf: Vec::new(),
            attrs: Vec::new(),
            last_attrs: None,
            last_attr_map: None,
            last_val: None,
            last_recorded: Ms::MIN,
            pending: None,
            held: None,
            acc5: Acc::new(FIVE_MIN, now),
            acc1h: Acc::new(HOUR, now),
            meter: saved.meter,
            st5: Vec::new(),
            st1h: Vec::new(),
            written5: saved.written5,
            written1h: saved.written1h,
        }
    }

    /// A new state. Returns whether the series' description changed.
    fn observe(&mut self, state: &State) -> bool {
        let ts = state.last_updated.as_millis();
        let a = &state.attributes;
        let text = |k: &str| a.get(k).and_then(Value::as_str).map(str::to_string);
        let val = Val::parse(&state.state);
        let mut meta = self.meta.clone();
        meta.name = text("friendly_name").or(meta.name);
        if a.contains_key("unit_of_measurement") {
            meta.unit = text("unit_of_measurement");
        }
        if a.contains_key("device_class") {
            meta.device_class = text("device_class");
        }
        if a.contains_key("state_class") {
            meta.state_class = text("state_class");
        }
        if let Val::Num(_) = val {
            meta.numeric = true;
        } else if !matches!(state.state.as_str(), "unavailable" | "unknown") {
            meta.numeric = false;
        }
        let changed = meta != self.meta;
        self.meta = meta;

        let same = self
            .last_attr_map
            .as_ref()
            .is_some_and(|m| Arc::ptr_eq(m, a) || **m == **a);
        if !same {
            let json: Arc<str> = serde_json::to_string(&**a).unwrap_or_default().into();
            if self.last_attrs.as_ref() != Some(&json) {
                self.attrs.push(Attrs {
                    ts,
                    json: json.clone(),
                });
                self.last_attrs = Some(json);
            }
            self.last_attr_map = Some(a.clone());
        }
        if self.last_val.as_ref() == Some(&val) {
            return changed;
        }
        self.last_val = Some(val.clone());
        self.stat_value(ts, val.num(), true);
        let sample = Sample { ts, val };
        let thin = self.rule.min_interval > 0
            && matches!(sample.val, Val::Num(_))
            && ts.saturating_sub(self.last_recorded) < self.rule.min_interval;
        if thin {
            self.pending = Some(sample);
        } else {
            // A held-back reading is older than this one, within the last interval: drop it.
            self.pending = None;
            self.last_recorded = ts;
            self.buf.push(sample);
        }
        changed
    }

    /// Feed the statistics a value (or the lack of one) at `ts`.
    fn stat_value(&mut self, ts: Ms, v: Option<f64>, count_meter: bool) {
        let class = self.meta.class();
        let meter = class.is_meter().then_some(&self.meter);
        let mut st5 = Vec::new();
        let mut st1h = Vec::new();
        self.acc5.advance(ts, self.held, meter, &mut st5);
        self.acc1h.advance(ts, self.held, meter, &mut st1h);
        self.acc5.feed(ts, self.held, v);
        self.acc1h.feed(ts, self.held, v);
        if count_meter
            && class.is_meter()
            && let Some(v) = v
        {
            let reset = self.last_attrs.as_deref().and_then(|j| {
                serde_json::from_str::<Value>(j)
                    .ok()?
                    .get("last_reset")?
                    .as_str()
                    .map(str::to_string)
            });
            self.meter.feed(class, v, reset.as_deref());
        }
        self.held = v;
        self.keep_stats(st5, st1h);
    }

    fn keep_stats(&mut self, st5: Vec<Stat>, st1h: Vec<Stat>) {
        let (w5, w1h) = (self.written5, self.written1h);
        self.st5.extend(st5.into_iter().filter(|s| s.start >= w5));
        self.st1h
            .extend(st1h.into_iter().filter(|s| s.start >= w1h));
    }

    /// Close finished periods and release a held-back reading whose interval has passed.
    fn tick(&mut self, now: Ms) {
        let meter = self.meta.class().is_meter().then_some(&self.meter);
        let mut st5 = Vec::new();
        let mut st1h = Vec::new();
        self.acc5.advance(now, self.held, meter, &mut st5);
        self.acc1h.advance(now, self.held, meter, &mut st1h);
        self.keep_stats(st5, st1h);
        if let Some(p) = &self.pending
            && now.saturating_sub(self.last_recorded) >= self.rule.min_interval
        {
            self.last_recorded = p.ts;
            if let Some(p) = self.pending.take() {
                self.buf.push(p);
            }
        }
    }
}

/// Record every state change and flush on a timer. Returns the history to query.
pub fn start(hass: &Hass, config_dir: &Path, config: HistoryConfig) -> Option<Arc<History>> {
    if !config.enabled {
        return None;
    }
    let dir: PathBuf = config_dir.join("history");
    let every =
        std::time::Duration::from_millis(u64::try_from(config.flush.0.max(1000)).unwrap_or(60_000));
    let h = match History::open(&dir, config) {
        Ok(h) => Arc::new(h),
        Err(e) => {
            tracing::error!("history: cannot open {}: {e}; not recording", dir.display());
            return None;
        }
    };
    let mut events = hass.bus().subscribe_lossless();
    // What was there before recording began.
    for s in hass.states().all() {
        h.record(&s);
    }
    let rec = h.clone();
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(every);
        timer.tick().await;
        loop {
            tokio::select! {
                ev = events.recv() => {
                    let Some(ev) = ev else { break };
                    if &*ev.event_type == EVENT_ENTITY_REGISTRY_UPDATED {
                        if let EventData::Json(d) = &ev.data
                            && let (Some(old), Some(new)) = (
                                d.get("old_entity_id").and_then(|v| v.as_str()),
                                d.get("entity_id").and_then(|v| v.as_str()),
                            )
                        {
                            rec.rename(old, new);
                        }
                        continue;
                    }
                    if &*ev.event_type != EVENT_STATE_CHANGED {
                        continue;
                    }
                    if let EventData::StateChanged { new_state: Some(s), .. } = &ev.data {
                        rec.record(s);
                    }
                }
                _ = timer.tick() => {
                    let r = rec.clone();
                    let _ = tokio::task::spawn_blocking(move || r.flush()).await;
                }
            }
        }
    });
    let u = h.usage();
    let bytes: u64 = u.tiers.iter().map(|t| t.bytes).sum();
    tracing::info!(
        "history: recording to {} ({:.1} of {} MB used)",
        dir.display(),
        bytes as f64 / 1_048_576.0,
        h.config.budget_mb
    );
    Some(h)
}

#[cfg(test)]
mod tests;
