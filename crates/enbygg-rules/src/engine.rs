//! The execution engine: schedules program instances by task and runs each cycle as a PLC
//! does (IEC 61131-3 §6.8.2):
//!
//! 1. **Input**: bound entity values are copied into the instance's variables (the input
//!    image), so the whole scan sees one consistent snapshot.
//! 2. **Execute**: the program body runs once, top to bottom.
//! 3. **Output**: bound outputs whose value changed are written to their entities, and
//!    requested service calls are issued, after the scan completes.
//!
//! The engine is synchronous and deterministic: the caller supplies the time. [`crate::runner`]
//! drives it from the event bus and a timer.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::{Map, Value as Json, json};

use crate::code::*;
use crate::value::{DAY_US, Ty, Value};
use crate::vm::{self, Fault, Machine, ScanEnv, ServiceRequest, WallClock};

/// A service call the engine wants made, and which program instance asked for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    /// `unit/instance`.
    pub source: String,
    pub request: ServiceRequest,
}

/// The last known state of an entity, as the engine reads it.
#[derive(Clone, Debug, Default)]
pub struct EntityValue {
    pub state: String,
    /// Shared with the state machine: a state change does not copy the attributes.
    pub attributes: Arc<Map<String, Json>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Running,
    /// Disabled by the user (`automation.turn_off`).
    Stopped,
    /// Stopped by a run-time error until the program is reloaded or restarted.
    Faulted(Fault),
}

struct Instance {
    spec: InstanceSpec,
    slots: Vec<Value>,
    status: Status,
    /// Cyclic tasks: when the next cycle is due.
    next_due: i64,
    /// On-change tasks: earliest timer or time-of-day deadline.
    wake: Option<i64>,
    dirty: bool,
    /// Last value written per output binding.
    last_out: Vec<Option<Value>>,
    trigger_prev: bool,
    scans: u64,
    overruns: u64,
    last_run: Option<i64>,
    /// Wall-clock µs of the last scan that issued commands (`last_triggered`).
    last_action: Option<i64>,
    /// Wall-clock µs of the last scan, so a monitor can tell how old its values are.
    last_scan_wall: Option<i64>,
    /// This instance's entry in `Engine::deadlines`.
    deadline: Option<i64>,
    /// Entity numbers of `code.inputs` and `code.outputs`.
    in_ids: Vec<u32>,
    out_ids: Vec<u32>,
    /// Event-driven cyclic tasks (see [`EventMode`]):
    /// how this instance is scheduled, decided when it is loaded;
    mode: EventMode,
    /// the time of its first cycle tick: ticks fall at `phase + k * interval`;
    phase: i64,
    /// slots left out of the rest check (timers' elapsed time);
    volatile: Vec<bool>,
    /// its variables before the current scan, to tell whether the scan changed anything;
    snap: Vec<Value>,
    /// whether the last scan changed nothing, so no tick needs to scan until an input, timer
    /// or time of day says so;
    resting: bool,
    /// scans in a row that changed something, and what changed in the last of them;
    restless: u32,
    restless_what: Option<String>,
    /// cycle ticks before `phase`, carried over online changes, for the savings shown.
    ticks_before: u64,
}

struct UnitState {
    name: String,
    globals: Vec<Value>,
    global_info: Vec<SlotInfo>,
    global_inputs: Vec<Binding>,
    global_outputs: Vec<Binding>,
    last_global_out: Vec<Option<Value>>,
    instances: Vec<Instance>,
    /// Entity numbers of `global_inputs` and `global_outputs`.
    gin_ids: Vec<u32>,
    gout_ids: Vec<u32>,
    /// Globals left out of the rest check, and their values before the current scan.
    gvolatile: Vec<bool>,
    gsnap: Vec<Value>,
}

/// Summary of one program instance, for `automation.*` entities and monitoring.
#[derive(Clone, Debug)]
pub struct InstanceInfo {
    /// `unit/instance`.
    pub key: String,
    pub unit: String,
    pub name: String,
    pub title: Option<String>,
    pub task: TaskSpec,
    pub status: Status,
    pub scans: u64,
    pub overruns: u64,
    pub last_action: Option<i64>,
}

#[derive(Default)]
pub struct Engine {
    units: Vec<UnitState>,
    /// Write every direct-address output (`io.*`) on the first scan, off as well as on, as a
    /// PLC writes its output image. Off by default; entities in the home always keep the rule
    /// that a restart only switches things on, never off what someone turned on.
    full_output_image: bool,
    entities: Entities,
    /// RETAIN values to restore when a unit is loaded for the first time: `unit/instance/path`.
    retained: HashMap<String, Value>,
    machine: Machine,
    /// Wall-clock µs at the start of the current run, for `last_action`.
    wall_us: i64,
    // Indices, so a state change touches only the programs that read the entity:
    /// Entity number → instances reading it (directly or through a global).
    readers: Vec<Vec<(usize, usize)>>,
    /// Entity number → whether some program writes it.
    writers: Vec<bool>,
    /// On-change and event instances waiting to run.
    pending: Vec<(usize, usize)>,
    /// (time, unit, instance) of every running instance's next cycle, timer or time of day.
    deadlines: BTreeSet<(i64, usize, usize)>,
    /// Instances with an event (SINGLE) task.
    singles: Vec<(usize, usize)>,
    /// Reused between runs, so a run does not allocate.
    due: Vec<(i64, usize, usize)>,
    /// Monotonic µs of the latest run, for the savings shown in monitoring.
    now: i64,
}

/// Entity states by number: each entity id is hashed once per change, not once per binding.
#[derive(Default)]
struct Entities {
    ids: HashMap<String, u32>,
    values: Vec<Option<EntityValue>>,
}

impl Entities {
    fn intern(&mut self, entity_id: &str) -> u32 {
        if let Some(&id) = self.ids.get(entity_id) {
            return id;
        }
        let id = self.values.len() as u32;
        self.ids.insert(entity_id.to_string(), id);
        self.values.push(None);
        id
    }

    fn get(&self, id: u32) -> Option<&EntityValue> {
        self.values.get(id as usize)?.as_ref()
    }
}

impl Instance {
    /// Whether an input change schedules this instance (on-change tasks, and cyclic tasks
    /// that skip idle scans).
    fn wakes_on_change(&self) -> bool {
        matches!(self.spec.task.kind, TaskKind::OnChange) || self.mode != EventMode::Off
    }

    /// Cycle ticks since the program was first loaded: the scans a cyclic task would have run.
    fn ticks(&self, now: i64) -> u64 {
        match self.spec.task.kind {
            TaskKind::Cyclic { interval } if interval > 0 && now >= self.phase => {
                self.ticks_before + ((now - self.phase) / interval) as u64 + 1
            }
            _ => self.ticks_before,
        }
    }
}

/// The first cycle tick (`phase + k * interval`) at or after `t`.
fn tick_at_or_after(phase: i64, interval: i64, t: i64) -> i64 {
    if t <= phase || interval <= 0 {
        return phase.max(t);
    }
    phase + (t - phase + interval - 1) / interval * interval
}

/// Slots whose change does not count against rest: the elapsed time `ET` of TON, TOF and TP,
/// which moves on every scan while they run. Their deadlines are scheduled instead.
fn volatile_slots(slots: &[SlotInfo]) -> Vec<bool> {
    let paths: std::collections::HashSet<&str> = slots.iter().map(|s| s.path.as_str()).collect();
    slots
        .iter()
        .map(|s| {
            s.ty == Ty::Time
                && s.path
                    .strip_suffix(".ET")
                    .is_some_and(|base| paths.contains(format!("{base}._START").as_str()))
        })
        .collect()
}

/// The first slot that differs between `before` and `after`, ignoring volatile ones.
fn changed(before: &[Value], after: &[Value], volatile: &[bool]) -> Option<usize> {
    before
        .iter()
        .zip(after)
        .enumerate()
        .find(|(i, (a, b))| a != b && !volatile.get(*i).copied().unwrap_or(false))
        .map(|(i, _)| i)
}

/// The name to show for a variable that keeps changing: the first visible one that changed,
/// or the one found.
fn rest_name(
    slots: &[SlotInfo],
    before: &[Value],
    after: &[Value],
    volatile: &[bool],
    found: usize,
) -> String {
    let visible = (0..slots.len().min(after.len())).find(|&i| {
        slots[i].visible
            && before.get(i) != after.get(i)
            && !volatile.get(i).copied().unwrap_or(false)
    });
    slots
        .get(visible.unwrap_or(found))
        .map_or_else(String::new, |s| s.path.clone())
}

fn key(unit: &str, inst: &str) -> String {
    format!("{unit}/{inst}")
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write every direct-address output (`AT %Q…`, `io.*`) on a program's first scan, as a PLC
    /// does, instead of only switching things on. For PLC nodes, whose pins are the program's
    /// own; other entities keep the restart rule.
    pub fn set_full_output_image(&mut self, on: bool) {
        self.full_output_image = on;
    }

    /// Values of RETAIN variables saved by a previous run, restored on cold start.
    pub fn set_retained(&mut self, retained: HashMap<String, Value>) {
        self.retained = retained;
    }

    /// Load (or replace) a compiled unit. Replacing is an online change: variables that keep
    /// their path and type keep their values, so timers and latches continue.
    pub fn load(&mut self, name: &str, unit: CompiledUnit, now: i64) {
        let old = self
            .units
            .iter()
            .position(|u| u.name == name)
            .map(|i| self.units.remove(i));
        let mut globals: Vec<Value> = unit.globals.iter().map(|s| s.init.clone()).collect();
        if let Some(old) = &old {
            carry_over(&old.global_info, &old.globals, &unit.globals, &mut globals);
        } else {
            for (i, s) in unit.globals.iter().enumerate() {
                if s.retain
                    && let Some(v) = self.retained.get(&format!("{name}//{}", s.path))
                {
                    globals[i] = s.ty.normalize(v.clone());
                }
            }
        }
        let mut instances = Vec::new();
        for spec in unit.instances {
            let mut slots: Vec<Value> = spec.code.slots.iter().map(|s| s.init.clone()).collect();
            let previous = old
                .as_ref()
                .and_then(|o| o.instances.iter().find(|i| i.spec.name == spec.name));
            let mut status = Status::Running;
            let mut last_out = vec![None; spec.code.outputs.len()];
            let (mut scans, mut overruns, mut last_action) = (0, 0, None);
            let mut ticks_before = 0;
            match previous {
                Some(p) => {
                    carry_over(&p.spec.code.slots, &p.slots, &spec.code.slots, &mut slots);
                    if p.status == Status::Stopped {
                        status = Status::Stopped;
                    }
                    for (i, b) in spec.code.outputs.iter().enumerate() {
                        if let Some(j) = p
                            .spec
                            .code
                            .outputs
                            .iter()
                            .position(|o| o.entity == b.entity && o.var == b.var)
                        {
                            last_out[i] = p.last_out[j].clone();
                        }
                    }
                    (scans, overruns, last_action) = (p.scans, p.overruns, p.last_action);
                    ticks_before = p.ticks(now);
                }
                None => {
                    for (i, s) in spec.code.slots.iter().enumerate() {
                        if s.retain
                            && let Some(v) = self
                                .retained
                                .get(&format!("{name}/{}/{}", spec.name, s.path))
                        {
                            slots[i] = s.ty.normalize(v.clone());
                        }
                    }
                }
            }
            let mode = match spec.task.kind {
                TaskKind::Cyclic { .. } if spec.code.event_blockers.is_empty() => spec.code.events,
                _ => EventMode::Off,
            };
            let volatile = volatile_slots(&spec.code.slots);
            instances.push(Instance {
                mode,
                phase: now,
                volatile,
                snap: Vec::new(),
                resting: false,
                restless: 0,
                restless_what: None,
                ticks_before,
                spec,
                slots,
                status,
                next_due: now,
                wake: None,
                dirty: true,
                last_out,
                trigger_prev: false,
                scans,
                overruns,
                last_run: None,
                last_action,
                last_scan_wall: None,
                deadline: None,
                in_ids: Vec::new(),
                out_ids: Vec::new(),
            });
        }
        let last_global_out = match &old {
            Some(o) => unit
                .global_outputs
                .iter()
                .map(|b| {
                    o.global_outputs
                        .iter()
                        .position(|x| x.entity == b.entity && x.var == b.var)
                        .and_then(|j| o.last_global_out[j].clone())
                })
                .collect(),
            None => vec![None; unit.global_outputs.len()],
        };
        let state = UnitState {
            name: name.to_string(),
            globals,
            global_info: unit.globals,
            global_inputs: unit.global_inputs,
            global_outputs: unit.global_outputs,
            last_global_out,
            instances,
            gin_ids: Vec::new(),
            gout_ids: Vec::new(),
            gvolatile: Vec::new(),
            gsnap: Vec::new(),
        };
        let mut state = state;
        state.gvolatile = volatile_slots(&state.global_info);
        self.units.push(state);
        self.units.sort_by(|a, b| a.name.cmp(&b.name));
        self.reindex();
    }

    /// Rebuild the indices after units were added or removed (positions changed).
    fn reindex(&mut self) {
        self.readers.clear();
        self.writers.clear();
        self.pending.clear();
        self.deadlines.clear();
        self.singles.clear();
        // Number every bound entity, then index readers and writers by number.
        let ents = &mut self.entities;
        let ids = |ents: &mut Entities, bs: &[Binding]| -> Vec<u32> {
            bs.iter().map(|b| ents.intern(&b.entity)).collect()
        };
        for u in &mut self.units {
            u.gin_ids = ids(ents, &u.global_inputs);
            u.gout_ids = ids(ents, &u.global_outputs);
            for inst in &mut u.instances {
                inst.in_ids = ids(ents, &inst.spec.code.inputs);
                inst.out_ids = ids(ents, &inst.spec.code.outputs);
            }
        }
        let n = ents.values.len();
        self.readers.resize_with(n, Vec::new);
        self.writers.resize(n, false);
        for (ui, u) in self.units.iter_mut().enumerate() {
            for &id in &u.gout_ids {
                self.writers[id as usize] = true;
            }
            for (ii, inst) in u.instances.iter_mut().enumerate() {
                for &id in inst.in_ids.iter().chain(&u.gin_ids) {
                    let r = &mut self.readers[id as usize];
                    if r.last() != Some(&(ui, ii)) {
                        r.push((ui, ii));
                    }
                }
                for &id in &inst.out_ids {
                    self.writers[id as usize] = true;
                }
                inst.deadline = None;
                if inst.status != Status::Running {
                    continue;
                }
                let at = match inst.spec.task.kind {
                    TaskKind::Cyclic { .. } if inst.mode != EventMode::Off => inst.wake,
                    TaskKind::Cyclic { .. } => Some(inst.next_due),
                    TaskKind::OnChange => inst.wake,
                    TaskKind::Single { .. } => {
                        self.singles.push((ui, ii));
                        None
                    }
                };
                if let Some(t) = at {
                    self.deadlines.insert((t, ui, ii));
                    inst.deadline = Some(t);
                }
                if inst.dirty && inst.wakes_on_change() {
                    self.pending.push((ui, ii));
                }
            }
        }
    }

    /// Move an instance's entry in the deadline index.
    fn set_deadline(&mut self, ui: usize, ii: usize, at: Option<i64>) {
        let Some(inst) = self.units.get_mut(ui).and_then(|u| u.instances.get_mut(ii)) else {
            return;
        };
        if inst.deadline == at {
            return;
        }
        if let Some(old) = inst.deadline.take() {
            self.deadlines.remove(&(old, ui, ii));
        }
        if let Some(t) = at {
            self.deadlines.insert((t, ui, ii));
            inst.deadline = Some(t);
        }
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.units.len();
        self.units.retain(|u| u.name != name);
        let removed = self.units.len() != before;
        if removed {
            self.reindex();
        }
        removed
    }

    pub fn unit_names(&self) -> Vec<String> {
        self.units.iter().map(|u| u.name.clone()).collect()
    }

    /// Record an entity's new state. Returns whether any program reads or writes it.
    pub fn set_entity(&mut self, entity_id: &str, value: Option<EntityValue>) -> bool {
        let id = self.entities.intern(entity_id) as usize;
        self.entities.values[id] = value;
        let mut used = self.writers.get(id).copied().unwrap_or(false);
        if let Some(readers) = self.readers.get(id).filter(|r| !r.is_empty()) {
            used = true;
            for &(ui, ii) in readers {
                let inst = &mut self.units[ui].instances[ii];
                if !inst.dirty {
                    inst.dirty = true;
                    if inst.wakes_on_change() {
                        self.pending.push((ui, ii));
                    }
                }
            }
        }
        used
    }

    /// Whether `entity_id` is bound in any loaded program.
    pub fn uses_entity(&self, entity_id: &str) -> bool {
        self.entities.ids.get(entity_id).is_some_and(|&id| {
            self.readers.get(id as usize).is_some_and(|r| !r.is_empty())
                || self.writers.get(id as usize).copied().unwrap_or(false)
        })
    }

    /// The earliest time something is due: a cyclic task, a timer or a time of day.
    pub fn next_deadline(&self) -> Option<i64> {
        self.deadlines.first().map(|d| d.0)
    }

    /// Whether some on-change or event program is waiting to run now.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Run everything that is due at `now` (monotonic µs) and return the service calls to make.
    /// `wall_us` is the wall-clock time (µs since the Unix epoch), recorded as `last_triggered`.
    pub fn run(&mut self, now: i64, clock: WallClock, wall_us: i64) -> Vec<Command> {
        self.wall_us = wall_us;
        self.now = now;
        let mut commands = Vec::new();
        // Event (SINGLE) tasks can be triggered by other programs' outputs: iterate a few rounds.
        let mut due = std::mem::take(&mut self.due);
        for round in 0..4 {
            due.clear();
            let pending = std::mem::take(&mut self.pending);
            for &(ui, ii) in &pending {
                let inst = &self.units[ui].instances[ii];
                if inst.status != Status::Running {
                    continue;
                }
                // Exact mode: an input change is seen on the next cycle tick, as a cyclic
                // task would see it.
                if inst.mode == EventMode::Exact
                    && let TaskKind::Cyclic { interval } = inst.spec.task.kind
                {
                    // A program scans at most once per tick, as a cyclic task does.
                    let from = inst.last_run.map_or(now, |l| now.max(l + 1));
                    let tick = tick_at_or_after(inst.phase, interval, from);
                    if tick > now {
                        let at = inst.deadline.map_or(tick, |d| d.min(tick));
                        self.set_deadline(ui, ii, Some(at));
                        continue;
                    }
                }
                due.push((inst.spec.task.priority, ui, ii));
            }
            self.pending = pending;
            self.pending.clear();
            if round == 0 {
                while let Some(&(t, ui, ii)) = self.deadlines.first() {
                    if t > now {
                        break;
                    }
                    self.deadlines.pop_first();
                    let inst = &mut self.units[ui].instances[ii];
                    inst.deadline = None;
                    // A late tick of a cyclic task that skips idle scans: count the missed
                    // cycles as the cyclic task would.
                    if let TaskKind::Cyclic { interval } = inst.spec.task.kind
                        && inst.mode != EventMode::Off
                        && interval > 0
                        && t > i64::MIN
                        && now - t >= interval
                    {
                        inst.overruns += ((now - t) / interval) as u64;
                    }
                    due.push((inst.spec.task.priority, ui, ii));
                }
            }
            for &(ui, ii) in &self.singles {
                let u = &mut self.units[ui];
                let inst = &mut u.instances[ii];
                let TaskKind::Single { trigger } = inst.spec.task.kind else {
                    continue;
                };
                let v = match trigger {
                    Addr::Glob(g) => u.globals.get(g as usize).is_some_and(Value::as_bool),
                    _ => false,
                };
                let rising = v && !inst.trigger_prev;
                inst.trigger_prev = v;
                if rising && inst.status == Status::Running {
                    due.push((inst.spec.task.priority, ui, ii));
                }
            }
            if due.is_empty() {
                break;
            }
            // IEC: lower PRIORITY numbers run first; equal priorities in declaration order.
            due.sort_unstable();
            due.dedup();
            for &(_, ui, ii) in &due {
                self.cycle(ui, ii, now, clock, &mut commands);
            }
        }
        self.due = due;
        commands
    }

    /// One cycle of one instance: input image, scan, output image.
    fn cycle(
        &mut self,
        ui: usize,
        ii: usize,
        now: i64,
        clock: WallClock,
        commands: &mut Vec<Command>,
    ) {
        let wall = self.wall_us;
        let u = &mut self.units[ui];
        let inst = &mut u.instances[ii];
        let code = inst.spec.code.clone();

        // 1. Input image.
        for (b, &id) in code.inputs.iter().zip(&inst.in_ids) {
            if let Some(v) = read_binding(b, self.entities.get(id))
                && let Addr::Rel(slot) = b.addr
                && let Some(s) = inst.slots.get_mut(slot as usize)
            {
                *s = v;
            }
        }
        refresh_global_inputs(u, &self.entities);
        let inst = &mut u.instances[ii];

        // Event-driven tasks: remember the variables, to tell afterwards whether the scan
        // changed anything. Globals are compared for on-change tasks too, so programs that
        // read a global another program wrote are woken.
        let check_rest = inst.mode != EventMode::Off;
        if check_rest {
            inst.snap.clear();
            inst.snap.extend_from_slice(&inst.slots);
        }
        let check_globals = (check_rest || inst.wakes_on_change()) && !u.globals.is_empty();
        if check_globals {
            u.gsnap.clear();
            u.gsnap.extend_from_slice(&u.globals);
        }

        // 2. Execute.
        let mut requests = Vec::new();
        let mut env = ScanEnv {
            now,
            clock,
            requests: &mut requests,
            budget: vm::DEFAULT_BUDGET,
            wake: None,
        };
        let result = vm::scan(
            &code,
            &mut inst.slots,
            &mut u.globals,
            &mut env,
            &mut self.machine,
        );
        let wake = env.wake;
        inst.dirty = false;
        inst.scans += 1;
        inst.last_run = Some(now);
        inst.last_scan_wall = Some(self.wall_us);
        if let Err(f) = result {
            tracing::error!("{}: stopped: {f}", key(&u.name, &inst.spec.name));
            inst.status = Status::Faulted(f);
            self.set_deadline(ui, ii, None);
            return;
        }

        // Did the scan change anything? A scan that changed nothing would change nothing if it
        // ran again with the same inputs, so the ticks until the next input change, timer or
        // time of day can be skipped (`EventMode`).
        let globals_changed =
            check_globals && changed(&u.gsnap, &u.globals, &u.gvolatile).is_some();
        let mut next_tick = Vec::new();
        if globals_changed {
            let me = (u.instances[ii].spec.task.priority, ii);
            for (j, other) in u.instances.iter_mut().enumerate() {
                if j == ii || other.status != Status::Running {
                    continue;
                }
                // In exact mode a program that comes earlier in the cycle sees the change on
                // the next tick, as it would in a cyclic task (it already had its turn).
                if other.mode == EventMode::Exact
                    && (other.spec.task.priority, j) < me
                    && let TaskKind::Cyclic { interval } = other.spec.task.kind
                {
                    other.dirty = true;
                    let tick = tick_at_or_after(other.phase, interval, now + 1);
                    next_tick.push((j, other.deadline.map_or(tick, |d| d.min(tick))));
                    continue;
                }
                if !other.dirty {
                    other.dirty = true;
                    if other.wakes_on_change() {
                        self.pending.push((ui, j));
                    }
                }
            }
        }
        for (j, at) in next_tick {
            self.set_deadline(ui, j, Some(at));
        }
        let u = &mut self.units[ui];
        let inst = &mut u.instances[ii];
        if check_rest {
            let what = if !requests.is_empty() {
                Some("it calls a service on every scan".to_string())
            } else if let Some(i) = changed(&inst.snap, &inst.slots, &inst.volatile) {
                Some(format!(
                    "`{}` changes on every scan",
                    rest_name(&code.slots, &inst.snap, &inst.slots, &inst.volatile, i)
                ))
            } else if globals_changed {
                Some("it changes a global variable on every scan".to_string())
            } else {
                None
            };
            inst.resting = what.is_none();
            if inst.resting {
                inst.restless = 0;
                inst.restless_what = None;
            } else {
                inst.restless = inst.restless.saturating_add(1);
                inst.restless_what = what;
            }
        }

        // Scheduling for the next cycle.
        match inst.spec.task.kind {
            TaskKind::Cyclic { interval } if inst.mode != EventMode::Off => {
                let tod = next_tod(&code.tod_wakes, clock.tod).map(|d| now + d);
                let timer = match (wake, tod) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                inst.wake = match (inst.mode, inst.resting) {
                    // At rest: sleep until a timer or time of day (an input change wakes it
                    // through `set_entity`), on a cycle tick.
                    (EventMode::Exact, true) => {
                        timer.map(|t| tick_at_or_after(inst.phase, interval, t))
                    }
                    // Still changing: scan on the next tick, as the cyclic task would.
                    (EventMode::Exact, false) => {
                        Some(tick_at_or_after(inst.phase, interval, now + 1))
                    }
                    (_, true) => timer,
                    // Fast: the cycle restarts at the event that woke the program.
                    (_, false) => Some(timer.map_or(now + interval, |t| t.min(now + interval))),
                };
            }
            TaskKind::Cyclic { interval } => {
                inst.next_due += interval;
                if inst.next_due <= now {
                    // Missed cycles are skipped, not run back to back.
                    let missed = (now - inst.next_due) / interval + 1;
                    inst.overruns += missed as u64;
                    inst.next_due += missed * interval;
                }
            }
            TaskKind::OnChange => {
                let tod = next_tod(&code.tod_wakes, clock.tod).map(|d| now + d);
                inst.wake = match (wake, tod) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            TaskKind::Single { .. } => {}
        }

        // 3. Output image: bound outputs that changed, then requested calls.
        let first = inst.scans == 1;
        let mut out = Vec::new();
        for (i, b) in code.outputs.iter().enumerate() {
            let Addr::Rel(slot) = b.addr else { continue };
            let Some(v) = inst.slots.get(slot as usize) else {
                continue;
            };
            if let Some(req) = output_request(
                b,
                v,
                inst.last_out[i].as_ref(),
                first,
                self.entities.get(inst.out_ids[i]),
                self.full_output_image,
            ) {
                out.push(req);
            }
            inst.last_out[i] = Some(v.clone());
        }
        for (i, b) in u.global_outputs.iter().enumerate() {
            let Addr::Glob(g) = b.addr else { continue };
            let Some(v) = u.globals.get(g as usize) else {
                continue;
            };
            if let Some(req) = output_request(
                b,
                v,
                u.last_global_out[i].as_ref(),
                u.last_global_out[i].is_none(),
                self.entities.get(u.gout_ids[i]),
                self.full_output_image,
            ) {
                out.push(req);
            }
            u.last_global_out[i] = Some(v.clone());
        }
        out.extend(requests);
        let inst = &mut u.instances[ii];
        let next = match inst.spec.task.kind {
            TaskKind::Cyclic { .. } if inst.mode != EventMode::Off => inst.wake,
            TaskKind::Cyclic { .. } => Some(inst.next_due),
            TaskKind::OnChange => inst.wake,
            TaskKind::Single { .. } => None,
        };
        if !out.is_empty() {
            inst.last_action = Some(wall);
            let source = key(&u.name, &inst.spec.name);
            commands.extend(out.into_iter().map(|request| Command {
                source: source.clone(),
                request,
            }));
        }
        self.set_deadline(ui, ii, next);
    }

    /// Enable or disable a program instance (`unit/instance`). Enabling a faulted instance
    /// restarts it with its current values.
    pub fn set_enabled(&mut self, key_: &str, enabled: bool, now: i64) -> bool {
        for u in &mut self.units {
            for i in &mut u.instances {
                if key(&u.name, &i.spec.name) == key_ {
                    i.status = if enabled {
                        Status::Running
                    } else {
                        Status::Stopped
                    };
                    i.dirty = true;
                    i.next_due = now;
                    self.reindex();
                    return true;
                }
            }
        }
        false
    }

    /// Forget what every output was last written as, so the next scan writes them all again:
    /// for when something outside the program changed them, like a PLC node setting its outputs
    /// to their safe values while stopped.
    pub fn rewrite_outputs(&mut self, now: i64) {
        for u in &mut self.units {
            for i in &mut u.instances {
                i.last_out.iter_mut().for_each(|v| *v = None);
                i.dirty = true;
                i.next_due = i.next_due.min(now);
            }
        }
        self.reindex();
    }

    /// Run a program instance on the next `run`, regardless of its task (`automation.trigger`).
    pub fn trigger(&mut self, key_: &str) -> bool {
        let found = self.units.iter().enumerate().find_map(|(ui, u)| {
            let ii = u
                .instances
                .iter()
                .position(|i| key(&u.name, &i.spec.name) == key_)?;
            Some((ui, ii, u.instances[ii].spec.task.kind.clone()))
        });
        let Some((ui, ii, kind)) = found else {
            return false;
        };
        match kind {
            TaskKind::Cyclic { .. } => {
                let inst = &mut self.units[ui].instances[ii];
                if inst.mode == EventMode::Off {
                    inst.next_due = i64::MIN;
                }
                inst.dirty = true;
                self.set_deadline(ui, ii, Some(i64::MIN));
            }
            _ => {
                self.units[ui].instances[ii].dirty = true;
                self.pending.push((ui, ii));
            }
        }
        true
    }

    pub fn instances(&self) -> Vec<InstanceInfo> {
        let mut out = Vec::new();
        for u in &self.units {
            for i in &u.instances {
                out.push(InstanceInfo {
                    key: key(&u.name, &i.spec.name),
                    unit: u.name.clone(),
                    name: i.spec.name.clone(),
                    title: i.spec.code.title.clone(),
                    task: i.spec.task.clone(),
                    status: i.status.clone(),
                    scans: i.scans,
                    overruns: i.overruns,
                    last_action: i.last_action,
                });
            }
        }
        out
    }

    /// [`Engine::monitor`] as of `now` (monotonic µs), for a simulation's own clock.
    pub fn monitor_at(&mut self, now: i64) -> Json {
        self.now = now;
        self.monitor()
    }

    /// Live values of every visible variable, like a PLC IDE's online view.
    pub fn monitor(&self) -> Json {
        let mut units = Vec::new();
        for u in &self.units {
            let globals: Map<String, Json> = u
                .global_info
                .iter()
                .zip(&u.globals)
                .map(|(s, v)| (s.path.clone(), display(s.ty, v)))
                .collect();
            let instances: Vec<Json> = u
                .instances
                .iter()
                .map(|i| {
                    let vars: Map<String, Json> = i
                        .spec
                        .code
                        .slots
                        .iter()
                        .zip(&i.slots)
                        .filter(|(s, _)| s.visible)
                        .map(|(s, v)| (s.path.clone(), display(s.ty, v)))
                        .collect();
                    let status = match &i.status {
                        Status::Running => json!("running"),
                        Status::Stopped => json!("stopped"),
                        Status::Faulted(f) => json!({"fault": f.to_string()}),
                    };
                    let types: Map<String, Json> = i
                        .spec
                        .code
                        .slots
                        .iter()
                        .filter(|s| s.visible)
                        .map(|s| (s.path.clone(), json!(s.ty.name())))
                        .collect();
                    json!({
                        "key": key(&u.name, &i.spec.name),
                        "name": i.spec.name,
                        "program": i.spec.code.name,
                        "last_action": i.last_action.map(|us| us / 1000),
                        "last_scan": i.last_scan_wall.map(|us| us / 1000),
                        "title": i.spec.code.title,
                        "task": task_json(&i.spec.task),
                        "status": status,
                        "scans": i.scans,
                        "overruns": i.overruns,
                        "events": events_json(i, self.now),
                        "inputs": i.spec.code.inputs.iter().map(|b| json!({"var": b.var, "entity": b.entity})).collect::<Vec<_>>(),
                        "outputs": i.spec.code.outputs.iter().map(|b| json!({"var": b.var, "entity": b.entity})).collect::<Vec<_>>(),
                        "vars": vars,
                        "types": types,
                    })
                })
                .collect();
            let global_types: Map<String, Json> = u
                .global_info
                .iter()
                .map(|s| (s.path.clone(), json!(s.ty.name())))
                .collect();
            units.push(json!({
                "unit": u.name,
                "globals": globals,
                "global_types": global_types,
                "instances": instances,
            }));
        }
        Json::Array(units)
    }

    /// Current values of all RETAIN variables, keyed `unit/instance/path` (globals:
    /// `unit//path`).
    pub fn retained(&self) -> HashMap<String, Value> {
        let mut out = self.retained.clone();
        for u in &self.units {
            for (s, v) in u.global_info.iter().zip(&u.globals) {
                if s.retain {
                    out.insert(format!("{}//{}", u.name, s.path), v.clone());
                }
            }
            for i in &u.instances {
                for (s, v) in i.spec.code.slots.iter().zip(&i.slots) {
                    if s.retain {
                        out.insert(format!("{}/{}/{}", u.name, i.spec.name, s.path), v.clone());
                    }
                }
            }
        }
        out
    }

    /// The value of a variable, for tests and tools: `unit/instance/path` or `unit//global`.
    pub fn var(&self, path: &str) -> Option<Value> {
        let mut parts = path.splitn(3, '/');
        let (unit, inst, var) = (parts.next()?, parts.next()?, parts.next()?);
        let u = self.units.iter().find(|u| u.name == unit)?;
        if inst.is_empty() {
            let i = u
                .global_info
                .iter()
                .position(|s| s.path.eq_ignore_ascii_case(var))?;
            return u.globals.get(i).cloned();
        }
        let i = u
            .instances
            .iter()
            .find(|i| i.spec.name.eq_ignore_ascii_case(inst))?;
        let s = i
            .spec
            .code
            .slots
            .iter()
            .position(|s| s.path.eq_ignore_ascii_case(var))?;
        i.slots.get(s).cloned()
    }

    /// Write a variable online, like a PLC IDE's "write value": `unit/instance/path`, or
    /// `unit//path` for a global. The program sees the new value on its next scan, which is
    /// requested at once. Variables bound to an entity are refused: an input is overwritten
    /// by the next scan, and an output follows the program. Returns the value as stored.
    pub fn write_var(&mut self, path: &str, value: &Json) -> Result<Json, String> {
        let mut parts = path.splitn(3, '/');
        let (unit, inst, var) = match (parts.next(), parts.next(), parts.next()) {
            (Some(u), Some(i), Some(v)) if !v.is_empty() => (u, i, v),
            _ => return Err(format!("{path:?} is not unit/program/variable")),
        };
        let ui = self
            .units
            .iter()
            .position(|u| u.name == unit)
            .ok_or_else(|| format!("no file {unit:?}"))?;
        let bound = |b: &[Binding]| b.iter().any(|b| b.var.eq_ignore_ascii_case(var));
        let u = &mut self.units[ui];
        let touched: Vec<usize> = if inst.is_empty() {
            if bound(&u.global_inputs) || bound(&u.global_outputs) {
                return Err(format!(
                    "{var} is tied to an entity; change the entity instead"
                ));
            }
            let si = u
                .global_info
                .iter()
                .position(|s| s.path.eq_ignore_ascii_case(var))
                .ok_or_else(|| format!("no global {var:?} in {unit}"))?;
            let v = parse_value(u.global_info[si].ty, value)?;
            u.globals[si] = v;
            (0..u.instances.len()).collect()
        } else {
            let ii = u
                .instances
                .iter()
                .position(|i| i.spec.name.eq_ignore_ascii_case(inst))
                .ok_or_else(|| format!("no program {inst:?} in {unit}"))?;
            let i = &mut u.instances[ii];
            if bound(&i.spec.code.inputs) || bound(&i.spec.code.outputs) {
                return Err(format!(
                    "{var} is tied to an entity; change the entity instead"
                ));
            }
            let si = i
                .spec
                .code
                .slots
                .iter()
                .position(|s| s.visible && s.path.eq_ignore_ascii_case(var))
                .ok_or_else(|| format!("no variable {var:?} in {inst}"))?;
            let ty = i.spec.code.slots[si].ty;
            i.slots[si] = parse_value(ty, value)?;
            vec![ii]
        };
        let mut stored = Json::Null;
        if let Some(v) = self.var(path) {
            stored = v.to_json();
        }
        for ii in touched {
            let i = &mut self.units[ui].instances[ii];
            i.dirty = true;
            if i.wakes_on_change() && i.status == Status::Running {
                self.pending.push((ui, ii));
            }
        }
        Ok(stored)
    }

    pub fn status(&self, key_: &str) -> Option<Status> {
        self.instances()
            .into_iter()
            .find(|i| i.key == key_)
            .map(|i| i.status)
    }
}

/// How a cyclic program is scheduled, and what skipping idle scans has saved.
fn events_json(i: &Instance, now: i64) -> Json {
    if !matches!(i.spec.task.kind, TaskKind::Cyclic { .. }) {
        return Json::Null;
    }
    let ticks = i.ticks(now);
    json!({
        "mode": i.mode.name(),
        "requested": i.spec.code.events.name(),
        "blockers": i.spec.code.event_blockers,
        "resting": i.resting,
        "cyclic_scans": ticks,
        "restless": if i.restless >= 3 { i.restless_what.clone() } else { None },
    })
}

fn task_json(t: &TaskSpec) -> Json {
    match t.kind {
        TaskKind::Cyclic { interval } => {
            json!({"name": t.name, "kind": "cyclic", "interval_ms": interval as f64 / 1000.0, "priority": t.priority})
        }
        TaskKind::Single { .. } => {
            json!({"name": t.name, "kind": "single", "priority": t.priority})
        }
        TaskKind::OnChange => json!({"name": t.name, "kind": "on_change"}),
    }
}

fn display(ty: Ty, v: &Value) -> Json {
    match (ty, v) {
        (Ty::Time, Value::Time(t)) => crate::value::format_time(*t).into(),
        (Ty::Tod, Value::Time(t)) => crate::value::format_tod(*t).into(),
        (_, v) => v.to_json(),
    }
}

/// A value typed in a monitoring view, for a variable of type `ty`.
fn parse_value(ty: Ty, v: &Json) -> Result<Value, String> {
    let bad = || format!("{v} is not a {}", ty.name());
    let text = v.as_str().map(str::trim);
    let value = match ty {
        Ty::Bool => match (v, text.map(str::to_ascii_uppercase).as_deref()) {
            (Json::Bool(b), _) => Value::Bool(*b),
            (Json::Number(n), _) if n.as_i64() == Some(0) || n.as_i64() == Some(1) => {
                Value::Bool(n.as_i64() == Some(1))
            }
            (_, Some("TRUE" | "1" | "ON")) => Value::Bool(true),
            (_, Some("FALSE" | "0" | "OFF")) => Value::Bool(false),
            _ => return Err(bad()),
        },
        Ty::String => Value::Str(Arc::from(text.ok_or_else(bad)?)),
        Ty::Time => match (v, text) {
            (Json::Number(n), _) => Value::Time((n.as_f64().ok_or_else(bad)? * 1000.0) as i64),
            (_, Some(t)) => Value::Time(parse_duration(t).ok_or_else(bad)?),
            _ => return Err(bad()),
        },
        Ty::Tod => Value::Time(parse_tod_literal(text.ok_or_else(bad)?).ok_or_else(bad)?),
        t if t.is_real() => Value::Real(match (v, text) {
            (Json::Number(n), _) => n.as_f64().ok_or_else(bad)?,
            (_, Some(t)) => t.replace('_', "").parse().map_err(|_| bad())?,
            _ => return Err(bad()),
        }),
        _ => {
            let i = match (v, text) {
                (Json::Number(n), _) => n.as_i64().ok_or_else(bad)?,
                (Json::Bool(b), _) => i64::from(*b),
                (_, Some(t)) => parse_int(t).ok_or_else(bad)?,
                _ => return Err(bad()),
            };
            Value::Int(i)
        }
    };
    Ok(ty.normalize(value))
}

/// `42`, `16#FF`, `2#1010`, `8#17`, with `_` separators.
fn parse_int(t: &str) -> Option<i64> {
    let t = t.replace('_', "");
    match t.split_once('#') {
        Some(("16", d)) => i64::from_str_radix(d, 16).ok(),
        Some(("8", d)) => i64::from_str_radix(d, 8).ok(),
        Some(("2", d)) => i64::from_str_radix(d, 2).ok(),
        Some(_) => None,
        None => t.parse().ok(),
    }
}

/// `T#1h30m`, `TIME#2.5s`, `500ms`, `-T#5s`, in microseconds.
pub(crate) fn parse_duration(t: &str) -> Option<i64> {
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t),
    };
    let lower = t.to_ascii_lowercase().replace('_', "");
    let body = lower
        .strip_prefix("time#")
        .or_else(|| lower.strip_prefix("t#"))
        .unwrap_or(&lower);
    if body.is_empty() {
        return None;
    }
    let mut total = 0.0f64;
    let mut rest = body;
    while !rest.is_empty() {
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let num: f64 = rest[..n].parse().ok()?;
        rest = &rest[n..];
        let (unit_us, len) = if rest.starts_with("ms") {
            (1e3, 2)
        } else if rest.starts_with("us") {
            (1.0, 2)
        } else if rest.starts_with('d') {
            (86_400e6, 1)
        } else if rest.starts_with('h') {
            (3_600e6, 1)
        } else if rest.starts_with('m') {
            (60e6, 1)
        } else if rest.starts_with('s') {
            (1e6, 1)
        } else {
            return None;
        };
        total += num * unit_us;
        rest = &rest[len..];
    }
    let us = total.round() as i64;
    Some(if neg { -us } else { us })
}

/// `TOD#07:30`, `07:30:15`, in microseconds after midnight.
fn parse_tod_literal(t: &str) -> Option<i64> {
    let lower = t.to_ascii_lowercase();
    let body = lower
        .strip_prefix("time_of_day#")
        .or_else(|| lower.strip_prefix("tod#"))
        .unwrap_or(&lower);
    let mut it = body.split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let s: f64 = it.next().map_or(Some(0.0), |s| s.parse().ok())?;
    if it.next().is_some()
        || !(0..24).contains(&h)
        || !(0..60).contains(&m)
        || !(0.0..60.0).contains(&s)
    {
        return None;
    }
    Some((h * 3600 + m * 60) * 1_000_000 + (s * 1e6).round() as i64)
}

/// Copy values from an old slot layout into a new one where path and type match.
fn carry_over(old_info: &[SlotInfo], old: &[Value], new_info: &[SlotInfo], new: &mut [Value]) {
    let by_path: HashMap<&str, (Ty, &Value)> = old_info
        .iter()
        .zip(old)
        .map(|(s, v)| (s.path.as_str(), (s.ty, v)))
        .collect();
    for (s, slot) in new_info.iter().zip(new.iter_mut()) {
        if let Some((ty, v)) = by_path.get(s.path.as_str())
            && *ty == s.ty
        {
            *slot = (*v).clone();
        }
    }
}

fn refresh_global_inputs(u: &mut UnitState, entities: &Entities) {
    for (b, &id) in u.global_inputs.iter().zip(&u.gin_ids) {
        if let Some(v) = read_binding(b, entities.get(id))
            && let Addr::Glob(g) = b.addr
            && let Some(s) = u.globals.get_mut(g as usize)
        {
            *s = v;
        }
    }
}

/// µs from `now_tod` until the next time of day in `wakes`.
fn next_tod(wakes: &[i64], now_tod: i64) -> Option<i64> {
    wakes
        .iter()
        .map(|w| {
            let d = (w - now_tod).rem_euclid(DAY_US);
            if d == 0 { DAY_US } else { d }
        })
        .min()
}

/// States that read as TRUE for a BOOL bound to an entity.
const TRUTHY: &[&str] = &[
    "on",
    "open",
    "opening",
    "closing",
    "home",
    "playing",
    "active",
    "true",
    "detected",
    "locked",
    "above_horizon",
];

/// Read an input binding from the entity's state. `None` keeps the variable's last value
/// (entity missing, unavailable or not convertible).
fn read_binding(b: &Binding, e: Option<&EntityValue>) -> Option<Value> {
    if b.kind == BindKind::Known {
        return Some(Value::Bool(e.is_some_and(|e| {
            !matches!(e.state.as_str(), "unavailable" | "unknown")
        })));
    }
    let e = e?;
    match &b.kind {
        BindKind::Attribute(a) => from_json(b, e.attributes.get(a)?),
        _ => {
            if matches!(e.state.as_str(), "unavailable" | "unknown") && b.ty != Ty::String {
                return None;
            }
            from_text(b, &e.state)
        }
    }
}

/// An attribute value: numbers and booleans directly, everything else as text.
fn from_json(b: &Binding, raw: &Json) -> Option<Value> {
    match (raw, &b.kind, b.ty) {
        (_, BindKind::StateIs(_), _) | (Json::String(_), _, _) => match raw {
            Json::String(s) => from_text(b, s),
            other => from_text(b, &other.to_string()),
        },
        (Json::Bool(v), _, Ty::Bool) => Some(Value::Bool(*v)),
        (Json::Number(n), _, Ty::Bool) => Some(Value::Bool(n.as_f64().is_some_and(|f| f != 0.0))),
        (Json::Number(n), _, ty) if !matches!(ty, Ty::String | Ty::Tod | Ty::Time) => {
            Some(ty.normalize(Value::Real(n.as_f64()?)))
        }
        (Json::Bool(v), _, ty) if !matches!(ty, Ty::String | Ty::Tod | Ty::Time) => {
            Some(ty.normalize(Value::Real(f64::from(u8::from(*v)))))
        }
        (other, _, _) => from_text(b, &other.to_string()),
    }
}

/// A state or text attribute, without allocating except for STRING variables.
fn from_text(b: &Binding, text: &str) -> Option<Value> {
    Some(match (&b.kind, b.ty) {
        (BindKind::StateIs(want), _) => Value::Bool(text.eq_ignore_ascii_case(want)),
        (_, Ty::Bool) => Value::Bool(TRUTHY.iter().any(|t| text.eq_ignore_ascii_case(t))),
        (_, Ty::String) => Value::Str(Arc::from(text)),
        (_, Ty::Tod) => Value::Time(parse_tod(text)?),
        (_, Ty::Time) => Value::Time((text.trim().parse::<f64>().ok()? * 1e6).round() as i64),
        (_, ty) => ty.normalize(Value::Real(text.trim().parse().ok()?)),
    })
}

fn parse_tod(s: &str) -> Option<i64> {
    let mut parts = s.trim().split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next().unwrap_or("0").parse().ok()?;
    let sec: f64 = parts.next().unwrap_or("0").parse().ok()?;
    Some((h * 3600 + m * 60) * 1_000_000 + (sec * 1e6) as i64)
}

/// The service call that brings an entity to an output's value, if one is needed.
fn output_request(
    b: &Binding,
    v: &Value,
    last: Option<&Value>,
    first: bool,
    current: Option<&EntityValue>,
    full_image: bool,
) -> Option<ServiceRequest> {
    if last == Some(v) {
        return None;
    }
    let domain = b.entity.split('.').next().unwrap_or_default().to_string();
    let active = match v {
        Value::Bool(x) => *x,
        Value::Int(i) => *i != 0,
        Value::Real(r) => *r != 0.0,
        Value::Str(s) => !s.is_empty(),
        Value::Time(_) => true,
    };
    let own_pin = full_image && b.entity.starts_with("io.");
    if !own_pin && (first || last.is_none()) {
        // After a (re)start only switch things on, never off: restarting enbygg must not turn
        // off what someone switched on. Skip if the entity already matches.
        if !active {
            return None;
        }
        if let (Some(cur), Value::Bool(true)) = (current, v)
            && TRUTHY.contains(&cur.state.as_str())
            && b.data.is_empty()
        {
            return None;
        }
    }
    let mut data = Map::new();
    let service = match (domain.as_str(), v) {
        ("cover", Value::Bool(on)) => {
            if *on {
                "open_cover"
            } else {
                "close_cover"
            }
        }
        ("lock", Value::Bool(on)) => {
            if *on {
                "lock"
            } else {
                "unlock"
            }
        }
        (_, Value::Bool(true)) => {
            data.extend(b.data.clone());
            "turn_on"
        }
        (_, Value::Bool(false)) => "turn_off",
        ("light", Value::Int(_) | Value::Real(_)) => {
            let pct = v.as_real().clamp(0.0, 100.0);
            if pct <= 0.0 {
                "turn_off"
            } else {
                data.extend(b.data.clone());
                data.insert("brightness_pct".into(), json!(pct));
                "turn_on"
            }
        }
        ("number" | "input_number" | "io", _) => {
            data.insert("value".into(), v.to_json());
            "set_value"
        }
        ("climate", _) => {
            data.insert("temperature".into(), v.to_json());
            "set_temperature"
        }
        ("select" | "input_select", Value::Str(s)) => {
            data.insert("option".into(), json!(s.as_ref()));
            "select_option"
        }
        ("input_text" | "text", Value::Str(s)) => {
            data.insert("value".into(), json!(s.as_ref()));
            "set_value"
        }
        _ => {
            tracing::warn!("{}: cannot write a {} value to {}", b.var, b.ty, b.entity);
            return None;
        }
    };
    Some(ServiceRequest {
        domain,
        service: service.to_string(),
        entity_id: Some(b.entity.clone()),
        data,
    })
}
