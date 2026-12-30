#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use enbygg_core::{Context, EntityId, State, Timestamp};
use serde_json::{Value, json};

use crate::History;
use crate::config::{EntityRule, HistoryConfig, Keep};
use crate::model::{DAY, FIVE_MIN, HOUR, MINUTE, Ms, Val};
use crate::query::{Period, Resolution};
use crate::store::Tier;

/// 2026-12-18T00:00:00Z.
const T0: Ms = 1_797_552_000_000;

fn state(entity: &str, value: &str, ts: Ms, attrs: Value) -> State {
    let t = Timestamp::from_micros(ts * 1000);
    State {
        entity_id: EntityId::parse(entity).unwrap(),
        state: value.into(),
        attributes: Arc::new(attrs.as_object().cloned().unwrap_or_default()),
        last_changed: t,
        last_updated: t,
        last_reported: t,
        context: Context::default(),
    }
}

fn temp(h: &History, value: f64, ts: Ms) {
    h.record(&state(
        "sensor.attic_temperature",
        &value.to_string(),
        ts,
        json!({"unit_of_measurement": "°C", "state_class": "measurement", "friendly_name": "Attic temperature"}),
    ));
}

fn cfg() -> HistoryConfig {
    HistoryConfig::default()
}

#[test]
fn records_flushes_and_reads_back() {
    let dir = tempfile::tempdir().unwrap();
    let h = History::open_at(dir.path(), cfg(), T0).unwrap();
    for i in 0..120 {
        temp(
            &h,
            20.0 + f64::from(i % 10) / 10.0,
            T0 + i64::from(i) * 30_000,
        );
    }
    h.record(&state(
        "light.hall",
        "on",
        T0 + 1000,
        json!({"brightness": 128}),
    ));
    h.record(&state(
        "light.hall",
        "on",
        T0 + 2000,
        json!({"brightness": 255}),
    ));
    h.record(&state("light.hall", "off", T0 + 3000, json!({})));
    // Before the flush: from memory.
    let ids = vec![
        "sensor.attic_temperature".to_string(),
        "light.hall".to_string(),
    ];
    let mem = h.history(&ids, T0 - 1, T0 + HOUR, true, true);
    assert_eq!(mem[0].samples.len(), 120);
    h.flush_at(T0 + HOUR);
    let disk = h.history(&ids, T0 - 1, T0 + HOUR, true, true);
    assert_eq!(disk[0].samples, mem[0].samples);
    assert_eq!(disk[0].samples[1].val, Val::Num(20.1));
    // The light: two state changes; the brightness change is an attribute change only.
    let light = &disk[1];
    assert_eq!(
        light
            .samples
            .iter()
            .map(|s| s.val.to_state())
            .collect::<Vec<_>>(),
        ["on", "off"]
    );
    assert_eq!(light.attrs.len(), 3);
    assert!(light.attrs[1].json.contains("255"));

    // Start state: the reading in force at a later start, stamped with the start.
    let later = h.history(&ids[..1], T0 + 45 * MINUTE + 1, T0 + HOUR, true, false);
    assert_eq!(later[0].samples[0].ts, T0 + 45 * MINUTE + 1);
    assert_eq!(later[0].samples[0].val, Val::Num(20.0));

    // Reopened: the same, from disk.
    drop(h);
    let h = History::open_at(dir.path(), cfg(), T0 + HOUR).unwrap();
    let again = h.history(&ids, T0 - 1, T0 + HOUR, true, true);
    assert_eq!(again[0].samples, mem[0].samples);
    assert_eq!(
        h.meta("sensor.attic_temperature").unwrap().unit.as_deref(),
        Some("°C")
    );
}

#[test]
fn statistics_five_minute_hourly_and_days() {
    let dir = tempfile::tempdir().unwrap();
    let h = History::open_at(dir.path(), cfg(), T0).unwrap();
    // 10 °C for the first half of each hour, 20 °C for the second, for two days.
    for hour in 0..48 {
        let t = T0 + hour * HOUR;
        temp(&h, 10.0, t);
        temp(&h, 20.0, t + 30 * MINUTE);
    }
    h.flush_at(T0 + 48 * HOUR + 1);
    let ids = vec!["sensor.attic_temperature".to_string()];
    let hourly = h.statistics(&ids, T0, T0 + 48 * HOUR, Period::Hour, "UTC");
    let rows = &hourly[0].1;
    assert_eq!(rows.len(), 48);
    assert_eq!(rows[0].stat.mean, Some(15.0));
    assert_eq!(
        (rows[0].stat.min, rows[0].stat.max),
        (Some(10.0), Some(20.0))
    );
    assert_eq!(rows[0].end - rows[0].start, HOUR);
    let five = h.statistics(&ids, T0, T0 + HOUR, Period::FiveMin, "UTC");
    assert_eq!(five[0].1.len(), 12);
    assert_eq!(five[0].1[0].stat.mean, Some(10.0));
    assert_eq!(five[0].1[6].stat.mean, Some(20.0));
    // Days in Stockholm (UTC+1 in December): the first local day starts an hour before T0,
    // so it has 23 of our hours.
    let days = h.statistics(
        &ids,
        T0 - DAY,
        T0 + 3 * DAY,
        Period::Day,
        "Europe/Stockholm",
    );
    let d = &days[0].1;
    assert_eq!(d.len(), 3);
    assert_eq!(d[0].start, T0 - HOUR);
    assert_eq!(d[1].end - d[1].start, DAY);
    assert_eq!(d[1].stat.mean, Some(15.0));
    let weeks = h.statistics(
        &ids,
        T0 - 7 * DAY,
        T0 + 7 * DAY,
        Period::Week,
        "Europe/Stockholm",
    );
    assert_eq!(weeks[0].1.len(), 1, "both days are in the same week");
}

#[test]
fn meters_sum_like_ha_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let meter = |h: &History, kwh: f64, ts: Ms| {
        h.record(&state(
            "sensor.p1_energy",
            &kwh.to_string(),
            ts,
            json!({"unit_of_measurement": "kWh", "state_class": "total_increasing", "device_class": "energy"}),
        ));
    };
    let h = History::open_at(dir.path(), cfg(), T0).unwrap();
    meter(&h, 1000.0, T0);
    meter(&h, 1001.5, T0 + 10 * MINUTE);
    meter(&h, 1002.0, T0 + 70 * MINUTE);
    h.flush_at(T0 + 2 * HOUR);
    drop(h);
    // Restart: the meter's total survives, and counts what came during the downtime.
    let h = History::open_at(dir.path(), cfg(), T0 + 3 * HOUR).unwrap();
    meter(&h, 1004.0, T0 + 3 * HOUR + MINUTE);
    h.flush_at(T0 + 4 * HOUR + 1);
    let ids = vec!["sensor.p1_energy".to_string()];
    let rows = &h.statistics(&ids, T0, T0 + 5 * HOUR, Period::Hour, "UTC")[0].1;
    let sums: Vec<(Ms, Option<f64>, Option<f64>)> = rows
        .iter()
        .map(|r| ((r.start - T0) / HOUR, r.stat.state, r.stat.sum))
        .collect();
    assert_eq!(
        sums,
        [
            (0, Some(1001.5), Some(1.5)),
            (1, Some(1002.0), Some(2.0)),
            (3, Some(1004.0), Some(4.0))
        ]
    );
    assert_eq!(rows[0].stat.mean, None, "meters have no mean");
    let before = h
        .stat_before("sensor.p1_energy", Period::Hour, T0 + 3 * HOUR)
        .unwrap();
    assert_eq!(before.sum, Some(2.0));
}

#[test]
fn restart_keeps_this_hours_statistics() {
    let dir = tempfile::tempdir().unwrap();
    let h = History::open_at(dir.path(), cfg(), T0).unwrap();
    temp(&h, 10.0, T0);
    temp(&h, 30.0, T0 + 20 * MINUTE);
    h.flush_at(T0 + 25 * MINUTE);
    drop(h);
    let h = History::open_at(dir.path(), cfg(), T0 + 25 * MINUTE).unwrap();
    temp(&h, 30.0, T0 + 26 * MINUTE);
    temp(&h, 20.0, T0 + 40 * MINUTE);
    h.flush_at(T0 + HOUR + 1);
    let ids = vec!["sensor.attic_temperature".to_string()];
    let rows = &h.statistics(&ids, T0, T0 + HOUR, Period::Hour, "UTC")[0].1;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].stat.min, rows[0].stat.max),
        (Some(10.0), Some(30.0)),
        "the first readings count"
    );
    let five = &h.statistics(&ids, T0, T0 + HOUR, Period::FiveMin, "UTC")[0].1;
    let starts: Vec<Ms> = five.iter().map(|r| (r.start - T0) / FIVE_MIN).collect();
    let mut unique = starts.clone();
    unique.dedup();
    assert_eq!(starts, unique, "no period twice");
}

#[test]
fn min_interval_thins_raw_but_not_statistics() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = cfg();
    c.entity.insert(
        "sensor.*_temperature".into(),
        EntityRule {
            min_interval: Some(crate::config::Duration(MINUTE)),
            ..EntityRule::default()
        },
    );
    let h = History::open_at(dir.path(), c, T0).unwrap();
    for i in 0..60 {
        // Every 10 s, alternating 10 and 20.
        temp(&h, if i % 2 == 0 { 10.0 } else { 20.0 }, T0 + i * 10_000);
    }
    h.flush_at(T0 + 11 * MINUTE);
    let ids = vec!["sensor.attic_temperature".to_string()];
    let raw = &h.history(&ids, T0 - 1, T0 + HOUR, false, false)[0].samples;
    assert!(raw.len() <= 12, "about one a minute, got {}", raw.len());
    let five = &h.statistics(&ids, T0, T0 + 10 * MINUTE, Period::FiveMin, "UTC")[0].1;
    assert_eq!(
        five[0].stat.mean,
        Some(15.0),
        "statistics saw every reading"
    );
}

#[test]
fn retention_budget_and_graph_resolutions() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = cfg();
    c.keep_raw = Keep::For(2 * DAY);
    c.entity.insert(
        "sensor.price".into(),
        EntityRule {
            keep_raw: Some(Keep::Forever),
            ..EntityRule::default()
        },
    );
    let h = History::open_at(dir.path(), c, T0).unwrap();
    // Five days, a reading a minute.
    for m in 0..(5 * 24 * 60) {
        let t = T0 + m * MINUTE;
        temp(&h, 15.0 + (m % 60) as f64 / 10.0, t);
        h.record(&state(
            "sensor.price",
            &format!("{}", 1.0 + (m % 7) as f64 / 100.0),
            t,
            json!({}),
        ));
        if m % 60 == 59 {
            h.flush_at(t + 1);
        }
    }
    let end = T0 + 5 * DAY;
    h.maintain(end);
    let raw_days: Vec<String> = h
        .store
        .files(Tier::Raw)
        .iter()
        .map(|f| f.name.clone())
        .collect();
    assert_eq!(raw_days.len(), 5, "price keeps every day: {raw_days:?}");
    let ids = vec![
        "sensor.attic_temperature".to_string(),
        "sensor.price".to_string(),
    ];
    let old = h.history(&ids, T0 - 1, T0 + DAY, false, false);
    assert!(
        old[0].samples.is_empty(),
        "temperature readings past keep_raw are gone"
    );
    assert_eq!(old[1].samples.len(), 24 * 60, "the price is kept");

    // A graph of the whole window: raw readings are gone for the first days, so statistics
    // fill in; hourly ones for a coarse window.
    let g = h
        .graph("sensor.attic_temperature", T0, end, Some(100), None)
        .unwrap();
    assert_eq!(g.resolution[0].1, Resolution::Hour);
    assert!(g.points.len() <= 130, "{}", g.points.len());
    let p = g.points[0];
    assert!(p[2] < p[1] && p[1] < p[3], "a band around the mean: {p:?}");
    let fine = h
        .graph("sensor.attic_temperature", end - HOUR, end, Some(500), None)
        .unwrap();
    assert_eq!(fine.resolution, vec![(end - HOUR, Resolution::Raw)]);
    assert_eq!(fine.points.len(), 60);
    let thin = h
        .graph("sensor.attic_temperature", end - DAY, end, Some(200), None)
        .unwrap();
    assert!(thin.points.len() <= 220, "{}", thin.points.len());
    let gap = h
        .graph(
            "sensor.attic_temperature",
            T0,
            T0 + 2 * HOUR,
            Some(1000),
            None,
        )
        .unwrap();
    assert_eq!(
        gap.resolution[0].1,
        Resolution::FiveMin,
        "5-minute statistics where raw is gone"
    );

    // The budget: shrink it and the oldest raw days go first.
    let total = h.store.total_size();
    let mut c2 = h.config.clone();
    c2.budget_mb = 0;
    drop(h);
    let h = History::open_at(dir.path(), c2, end).unwrap();
    h.maintain(end + DAY + 1);
    let left = h.store.total_size();
    assert!(left < total, "{left} < {total}");
    assert!(h.store.files(Tier::Raw).len() <= 1);
}

#[test]
fn size_per_reading() {
    // 50 sensors, a reading every 10 s for a day: the README's figures.
    let dir = tempfile::tempdir().unwrap();
    let h = History::open_at(dir.path(), cfg(), T0).unwrap();
    let mut x: u64 = 1;
    let mut rand = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % 1000) as f64 / 1000.0
    };
    let mut vals = [20.0f64; 50];
    let mut readings = 0u64;
    for step in 0..8640i64 {
        for (i, v) in vals.iter_mut().enumerate() {
            *v = crate::model::tidy(*v + (rand() - 0.5) * 0.2, 1);
            let jitter = (rand() * 400.0) as i64;
            h.record(&state(
                &format!("sensor.s{i}"),
                &v.to_string(),
                T0 + step * 10_000 + jitter,
                json!({"unit_of_measurement": "°C"}),
            ));
            readings += 1;
        }
        if step % 6 == 5 {
            h.flush_at(T0 + step * 10_000 + 1000);
        }
    }
    h.flush_at(T0 + DAY + 1);
    let open = h.store.total_size();
    h.maintain(T0 + 2 * DAY);
    let raw = h.store.files(Tier::Raw)[0].size;
    let per = raw as f64 / readings as f64;
    eprintln!(
        "{readings} readings: {open} bytes while open, raw day {raw} bytes sealed = {per:.2} bytes/reading"
    );
    assert!(per < 4.0, "{per:.2} bytes a reading");
}

#[test]
fn graph_holds_the_last_value_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let h = History::open_at(dir.path(), cfg(), T0).unwrap();
    // One reading, then nothing: the sensor still reads 3 an hour later.
    temp(&h, 3.0, T0 + 1000);
    let end = T0 + HOUR;
    let g = h
        .graph("sensor.attic_temperature", T0, end, Some(500), Some(end))
        .unwrap();
    assert_eq!(
        g.points,
        vec![
            [(T0 + 1000) as f64, 3.0, 3.0, 3.0],
            [end as f64, 3.0, 3.0, 3.0]
        ],
        "a flat line to the end, not a lone point"
    );
    // A sensor that is gone isn't held: its line ends at its last reading.
    let gone = h
        .graph("sensor.attic_temperature", T0, end, Some(500), None)
        .unwrap();
    assert_eq!(gone.points.len(), 1);

    // Not past "unavailable": the line stops where the value did.
    h.record(&state(
        "sensor.attic_temperature",
        "unavailable",
        T0 + 2000,
        json!({}),
    ));
    let g = h
        .graph("sensor.attic_temperature", T0, end, Some(500), Some(end))
        .unwrap();
    assert_eq!(g.points.len(), 1, "{:?}", g.points);
}

#[test]
fn a_renamed_entity_keeps_its_history() {
    let dir = tempfile::tempdir().unwrap();
    let h = History::open_at(dir.path(), cfg(), T0).unwrap();
    // An entity that was deleted left history under the id the user now wants.
    h.record(&state("sensor.outdoor", "1", T0, json!({})));
    for i in 0..10 {
        temp(&h, 20.0 + f64::from(i), T0 + i64::from(i) * 60_000);
    }
    h.rename("sensor.attic_temperature", "sensor.outdoor");
    // New readings continue the same series.
    h.record(&state(
        "sensor.outdoor",
        "31",
        T0 + 20 * MINUTE,
        json!({"unit_of_measurement": "°C"}),
    ));
    h.flush_at(T0 + HOUR);
    let ids = vec!["sensor.outdoor".to_string()];
    let got = h.history(&ids, T0 - 1, T0 + HOUR, true, true);
    assert_eq!(got[0].samples.len(), 11);
    assert_eq!(got[0].samples[0].val, Val::Num(20.0));
    assert!(h.meta("sensor.attic_temperature").is_none());
    // The deleted entity's history is out of the way, not mixed in.
    let retired: Vec<_> = h
        .entities()
        .into_iter()
        .filter(|m| m.entity_id.starts_with("sensor.outdoor~"))
        .collect();
    assert_eq!(retired.len(), 1);

    // The rename survives a restart.
    drop(h);
    let h = History::open_at(dir.path(), cfg(), T0 + HOUR).unwrap();
    let again = h.history(&ids, T0 - 1, T0 + HOUR, true, true);
    assert_eq!(again[0].samples.len(), 11);
    // Renaming something with no history does nothing.
    h.rename("sensor.never_recorded", "sensor.y");
    assert!(h.meta("sensor.y").is_none());
}
