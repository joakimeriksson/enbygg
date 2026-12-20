//! Simulation: run a compiled file against simulated devices on a clock of its own, to see
//! what the rules would do without touching anything real.
//!
//! The simulated home is small and predictable: every entity the file binds starts in the state
//! given, inputs change when the scenario says, and the services the programs call act on the
//! simulated entities (a light turned on reads `on` afterwards, so programs that read their own
//! outputs see them). The engine is the real one, scheduling included, so timers, edges and
//! event-driven scans behave exactly as they would at home.
//!
//! Pure and deterministic: no threads, no I/O, no wall clock. Also built for the browser.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Map, Value as Json, json};

use crate::code::CompiledUnit;
use crate::engine::{Command, Engine, EntityValue};
use crate::value::DAY_US;
use crate::vm::WallClock;

/// One change in the scenario: at `t` µs after the start, `entity` becomes `state`.
#[derive(Clone, Debug)]
pub struct SimInput {
    pub t: i64,
    pub entity: String,
    pub state: String,
}

#[derive(Clone, Debug, Default)]
pub struct SimSetup {
    /// Time of day at the start, µs after midnight.
    pub start_tod: i64,
    /// Day of the week at the start, 1 = Monday.
    pub weekday: u8,
    /// Entity states at the start. Bound entities not listed start as `off`.
    pub initial: BTreeMap<String, EntityValue>,
    pub inputs: Vec<SimInput>,
    /// How long to simulate, µs.
    pub until: i64,
}

/// What happened, for display.
#[derive(Clone, Debug)]
pub struct SimResult {
    /// Every service call: (µs, service, entity id, data).
    pub calls: Vec<(i64, String, String, Map<String, Json>)>,
    /// Every state change of a bound entity, from inputs and from calls: (µs, entity, state).
    pub changes: Vec<(i64, String, String)>,
    /// Entity states at the end.
    pub states: BTreeMap<String, String>,
    /// The engine's monitoring view at the end (live variables, timers, savings).
    pub monitor: Json,
    pub scans: u64,
}

impl SimResult {
    pub fn to_json(&self) -> Json {
        json!({
            "calls": self.calls.iter().map(|(t, s, e, d)| json!({"t": t / 1000, "service": s, "entity": e, "data": d})).collect::<Vec<_>>(),
            "changes": self.changes.iter().map(|(t, e, s)| json!({"t": t / 1000, "entity": e, "state": s})).collect::<Vec<_>>(),
            "states": self.states,
            "monitor": self.monitor,
            "scans": self.scans,
        })
    }
}

/// Entity ids a compiled file reads or writes, inputs first.
pub fn bound_entities(unit: &CompiledUnit) -> (Vec<String>, Vec<String>) {
    let mut ins = BTreeSet::new();
    let mut outs = BTreeSet::new();
    for b in &unit.global_inputs {
        ins.insert(b.entity.clone());
    }
    for b in &unit.global_outputs {
        outs.insert(b.entity.clone());
    }
    for i in &unit.instances {
        for b in &i.code.inputs {
            ins.insert(b.entity.clone());
        }
        for b in &i.code.outputs {
            outs.insert(b.entity.clone());
        }
    }
    let ins: Vec<String> = ins.into_iter().filter(|e| !outs.contains(e)).collect();
    (ins, outs.into_iter().collect())
}

/// Devices a program names in its code without binding them, such as the targets of
/// `CALL_SERVICE` (`set ventilation to high`). Service names look the same as entity ids, so
/// only strings `known` accepts count. Notifiers are left out: they have no state to show.
pub fn named_entities(unit: &CompiledUnit, known: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = BTreeSet::new();
    for i in &unit.instances {
        for c in &i.code.consts {
            if let crate::value::Value::Str(s) = c
                && !s.starts_with("notify.")
                && known(s)
            {
                out.insert(s.to_string());
            }
        }
    }
    out.into_iter().collect()
}

/// Bound inputs and outputs, with the devices the program names added to the outputs: what a
/// simulation shows. See [`bound_entities`] and [`named_entities`].
pub fn shown_entities(
    unit: &CompiledUnit,
    known: impl Fn(&str) -> bool,
) -> (Vec<String>, Vec<String>) {
    let (ins, mut outs) = bound_entities(unit);
    for e in named_entities(unit, known) {
        if !ins.contains(&e) && !outs.contains(&e) {
            outs.push(e);
        }
    }
    (ins, outs)
}

/// Longest simulation accepted: a week.
pub const MAX_UNTIL: i64 = 7 * DAY_US;

pub fn simulate(unit: CompiledUnit, setup: &SimSetup) -> SimResult {
    let until = setup.until.clamp(0, MAX_UNTIL);
    let (ins, outs) = bound_entities(&unit);
    let mut states: BTreeMap<String, EntityValue> = BTreeMap::new();
    for id in ins.iter().chain(&outs) {
        let v = setup
            .initial
            .get(id)
            .cloned()
            .unwrap_or_else(|| EntityValue {
                state: "off".into(),
                ..Default::default()
            });
        states.insert(id.clone(), v);
    }
    // Devices the caller gives a starting state for, such as the targets of service calls.
    for (id, v) in &setup.initial {
        states.entry(id.clone()).or_insert_with(|| v.clone());
    }
    // Entities the file does not bind but the scenario changes still count (e.g. sun.sun).
    for i in &setup.inputs {
        states
            .entry(i.entity.clone())
            .or_insert_with(|| EntityValue {
                state: "off".into(),
                ..Default::default()
            });
    }
    let mut e = Engine::new();
    for (id, v) in &states {
        e.set_entity(id, Some(v.clone()));
    }
    e.load("sim", unit, 0);

    let mut inputs = setup.inputs.clone();
    inputs.sort_by_key(|i| i.t);
    let weekday = setup.weekday.clamp(1, 7);
    let clock = |t: i64| {
        let total = setup.start_tod + t;
        WallClock {
            tod: total.rem_euclid(DAY_US),
            weekday: ((u64::from(weekday) - 1 + total.div_euclid(DAY_US) as u64) % 7 + 1) as u8,
        }
    };
    let mut calls = Vec::new();
    let mut changes = Vec::new();
    let mut now = 0i64;
    let mut next = 0usize;
    // Guard against a program that keeps calling services that change its own inputs.
    let mut runs_at_now = 0u32;
    loop {
        if (e.has_pending() || e.next_deadline().is_some_and(|d| d <= now)) && runs_at_now < 64 {
            runs_at_now += 1;
            let commands = e.run(now, clock(now), now);
            for Command { request: r, .. } in commands {
                let entity = r.entity_id.clone().unwrap_or_default();
                let service = format!("{}.{}", r.domain, r.service);
                if let Some(new) = apply(&service, states.get(&entity), &r.data)
                    && states.get(&entity).is_none_or(|old| {
                        old.state != new.state || old.attributes != new.attributes
                    })
                {
                    if states.get(&entity).is_none_or(|old| old.state != new.state) {
                        changes.push((now, entity.clone(), new.state.clone()));
                    }
                    states.insert(entity.clone(), new.clone());
                    e.set_entity(&entity, Some(new));
                }
                calls.push((now, service, entity, r.data));
            }
            continue;
        }
        let t = match (
            e.next_deadline().filter(|&d| d > now),
            inputs.get(next).map(|i| i.t),
        ) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => match a.or(b) {
                Some(t) => t,
                None => break,
            },
        };
        if t > until {
            break;
        }
        if t > now {
            runs_at_now = 0;
        }
        now = t.max(now);
        while next < inputs.len() && inputs[next].t <= now {
            let i = &inputs[next];
            next += 1;
            let old = states.get(&i.entity);
            if old.is_some_and(|o| o.state == i.state) {
                continue;
            }
            let v = EntityValue {
                state: i.state.clone(),
                attributes: old.map(|o| o.attributes.clone()).unwrap_or_default(),
            };
            changes.push((now, i.entity.clone(), i.state.clone()));
            states.insert(i.entity.clone(), v.clone());
            e.set_entity(&i.entity, Some(v));
        }
    }
    let scans = e.instances().iter().map(|i| i.scans).sum();
    SimResult {
        calls,
        changes,
        states: states.into_iter().map(|(k, v)| (k, v.state)).collect(),
        monitor: e.monitor_at(until),
        scans,
    }
}

/// What a service call does to a simulated entity: lights, switches and the like turn on and
/// off; values are set. Anything else leaves it as it was.
fn apply(
    service: &str,
    old: Option<&EntityValue>,
    data: &Map<String, Json>,
) -> Option<EntityValue> {
    let (domain, verb) = service.split_once('.')?;
    let old_state = old.map_or("off", |o| o.state.as_str());
    let mut attrs: Map<String, Json> = old.map(|o| (*o.attributes).clone()).unwrap_or_default();
    let state = match (domain, verb) {
        ("notify" | "persistent_notification", _) => return None,
        (_, "turn_on") => {
            for (k, v) in data {
                if k != "entity_id" {
                    attrs.insert(k.clone(), v.clone());
                }
            }
            "on".to_string()
        }
        (_, "turn_off") => "off".to_string(),
        (_, "toggle") => if old_state == "on" { "off" } else { "on" }.to_string(),
        (_, "open_cover") => "open".to_string(),
        (_, "close_cover") => "closed".to_string(),
        (_, "lock") => "locked".to_string(),
        (_, "unlock") => "unlocked".to_string(),
        (_, "set_value") => data.get("value").map(json_text)?,
        (_, "select_option") => data.get("option").map(json_text)?,
        _ => return None,
    };
    Some(EntityValue {
        state,
        attributes: Arc::new(attrs),
    })
}

fn json_text(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        other => other.to_string(),
    }
}
