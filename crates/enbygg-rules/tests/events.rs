//! Event-driven cyclic tasks give the same results as scanning on every cycle.
//!
//! Each program runs twice over the same input sequence: once as IEC 61131-3 describes it
//! (`EventMode::Off`, a scan on every tick) and once skipping the ticks whose scan would change
//! nothing (`EventMode::Exact`). Both are driven the way the runner drives the engine: inputs
//! arrive at their own times, and the engine runs whenever something is pending or due. The
//! service calls (what reaches devices) must be identical, call for call and microsecond for
//! microsecond, and so must every variable except a timer's elapsed time.

use enbygg_rules::code::EventMode;
use enbygg_rules::{Command, Engine, EntityValue, Options, WallClock, compile_st};
use serde_json::Value as Json;

const MS: i64 = 1_000;
const S: i64 = 1_000_000;
const DAY: i64 = 86_400 * S;

/// One input change: at `t` µs, `entity` becomes `state`.
#[derive(Clone)]
struct Input {
    t: i64,
    entity: &'static str,
    state: &'static str,
}

fn input(t: i64, entity: &'static str, state: &'static str) -> Input {
    Input { t, entity, state }
}

struct Run {
    /// (time, call) for every service call made.
    calls: Vec<(i64, String)>,
    scans: u64,
    monitor: Json,
}

/// Run `src` in `mode` from 0 to `end` µs, the wall clock starting at `tod0` µs after midnight.
fn simulate(src: &str, mode: EventMode, inputs: &[Input], end: i64, tod0: i64) -> Run {
    let opts = Options {
        events: mode,
        ..Options::default()
    };
    let unit = compile_st(src, &opts).unwrap_or_else(|e| panic!("{e}"));
    let mut e = Engine::new();
    let mut inputs = inputs.to_vec();
    inputs.sort_by_key(|i| i.t);
    // Inputs present before the program starts.
    let mut next = 0;
    while next < inputs.len() && inputs[next].t <= 0 {
        set(&mut e, &inputs[next]);
        next += 1;
    }
    e.load("t", unit, 0);
    let clock = |t: i64| WallClock {
        tod: (tod0 + t).rem_euclid(DAY),
        weekday: 3,
    };
    let mut calls = Vec::new();
    let mut now = 0;
    loop {
        if e.has_pending() || e.next_deadline().is_some_and(|d| d <= now) {
            for Command { request: r, .. } in e.run(now, clock(now), now) {
                let data = if r.data.is_empty() {
                    String::new()
                } else {
                    format!(" {}", Json::Object(r.data))
                };
                calls.push((
                    now,
                    format!(
                        "{}.{} {}{data}",
                        r.domain,
                        r.service,
                        r.entity_id.unwrap_or_default()
                    ),
                ));
            }
            continue;
        }
        let at_input = inputs.get(next).map(|i| i.t);
        let t = match (e.next_deadline(), at_input) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => match a.or(b) {
                Some(t) => t,
                None => break,
            },
        };
        if t > end {
            break;
        }
        now = t.max(now);
        while next < inputs.len() && inputs[next].t <= now {
            set(&mut e, &inputs[next]);
            next += 1;
        }
    }
    let scans = e.instances().iter().map(|i| i.scans).sum();
    Run {
        calls,
        scans,
        monitor: e.monitor(),
    }
}

fn set(e: &mut Engine, i: &Input) {
    e.set_entity(
        i.entity,
        Some(EntityValue {
            state: i.state.into(),
            ..Default::default()
        }),
    );
}

/// Every visible variable except timers' elapsed time, which a resting program does not
/// update between deadlines (nothing reads it: programs that do are not converted).
fn vars(m: &Json) -> Vec<(String, Json)> {
    let mut out = Vec::new();
    for u in m.as_array().into_iter().flatten() {
        for (k, v) in u["globals"].as_object().into_iter().flatten() {
            out.push((format!("//{k}"), v.clone()));
        }
        for i in u["instances"].as_array().into_iter().flatten() {
            for (k, v) in i["vars"].as_object().into_iter().flatten() {
                if !k.ends_with(".ET") {
                    out.push((format!("{}/{k}", i["name"]), v.clone()));
                }
            }
        }
    }
    out
}

/// Run both ways and require identical calls and variables. Returns (cyclic, event) scans.
fn same(src: &str, inputs: &[Input], end: i64, tod0: i64) -> (u64, u64) {
    let cyclic = simulate(src, EventMode::Off, inputs, end, tod0);
    let event = simulate(src, EventMode::Exact, inputs, end, tod0);
    assert!(!cyclic.calls.is_empty(), "the scenario should do something");
    assert_eq!(event.calls, cyclic.calls, "calls differ");
    assert_eq!(
        vars(&event.monitor),
        vars(&cyclic.monitor),
        "variables differ"
    );
    (cyclic.scans, event.scans)
}

/// A small deterministic random source (no dependency needed).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Random on/off changes of `entities`, at arbitrary µs (not on cycle ticks).
fn random_inputs(
    seed: u64,
    entities: &[&'static str],
    n: usize,
    end: i64,
    min_gap: i64,
) -> Vec<Input> {
    let mut r = Lcg(seed);
    let mut out = Vec::new();
    let mut t = 0;
    for _ in 0..n {
        t += min_gap + r.below((end / n as i64).max(1) as u64) as i64;
        if t > end {
            break;
        }
        let e = entities[r.below(entities.len() as u64) as usize];
        out.push(input(t, e, if r.below(2) == 0 { "on" } else { "off" }));
    }
    out
}

const HALL: &str = r#"
PROGRAM Hall
VAR_INPUT
  motion : BOOL; {entity 'binary_sensor.motion'}
  dark   : BOOL; {entity 'binary_sensor.dark'}
END_VAR
VAR_OUTPUT
  lamp : BOOL; {entity 'light.hall'}
END_VAR
VAR
  settle : TON;
  hold   : TOF;
END_VAR
settle(IN := motion AND dark, PT := T#2s);
hold(IN := settle.Q, PT := T#30s);
lamp := hold.Q;
END_PROGRAM
"#;

const PRESSES: &str = r#"
PROGRAM Presses
VAR_INPUT
  button : BOOL; {entity 'binary_sensor.button'}
  reset  : BOOL; {entity 'binary_sensor.reset'}
END_VAR
VAR_OUTPUT
  done  : BOOL; {entity 'switch.done'}
  pulse : BOOL; {entity 'switch.pulse'}
END_VAR
VAR
  edge  : R_TRIG;
  fall  : F_TRIG;
  count : CTU;
  blink : TP;
  falls : INT;
END_VAR
edge(CLK := button);
fall(CLK := button);
IF fall.Q THEN falls := falls + 1; END_IF;
count(CU := button, R := reset, PV := 3);
done := count.Q;
blink(IN := edge.Q, PT := T#1s);
pulse := blink.Q;
END_PROGRAM
"#;

const NIGHT: &str = r#"
PROGRAM Night
VAR_INPUT
  door : BOOL; {entity 'binary_sensor.door'}
END_VAR
VAR_OUTPUT
  siren  : BOOL; {entity 'switch.siren'}
  heater : BOOL; {entity 'switch.heater'}
END_VAR
VAR
  latch : SR;
  night : BOOL;
END_VAR
night := NOW_TOD() >= TOD#22:00:00 OR NOW_TOD() < TOD#06:00:00;
latch(S1 := door AND night, R := NOT night);
siren := latch.Q1;
heater := NOT night AND NOT door;
END_PROGRAM
"#;

/// Two programs talking through a global; `Late` is declared first, so in a cyclic task it
/// sees what `Early` wrote one tick later.
const GLOBALS: &str = r#"
VAR_GLOBAL request : BOOL; END_VAR
PROGRAM Late
VAR_EXTERNAL request : BOOL; END_VAR
VAR_OUTPUT o : BOOL; {entity 'switch.o'} END_VAR
VAR t : TON; END_VAR
t(IN := request, PT := T#500ms);
o := t.Q;
END_PROGRAM
PROGRAM Early
VAR_INPUT b : BOOL; {entity 'binary_sensor.b'} END_VAR
VAR_EXTERNAL request : BOOL; END_VAR
request := b;
END_PROGRAM
"#;

#[test]
fn timers_give_identical_calls() {
    let inputs = [
        input(0, "binary_sensor.dark", "on"),
        input(1_234_567, "binary_sensor.motion", "on"),
        input(2_100_000, "binary_sensor.motion", "off"), // too short for the 2 s settle
        input(5 * S + 17, "binary_sensor.motion", "on"),
        input(9 * S, "binary_sensor.motion", "off"),
        input(20 * S + 3, "binary_sensor.motion", "on"), // retriggers the off delay
        input(25 * S, "binary_sensor.motion", "off"),
        input(40 * S, "binary_sensor.dark", "off"),
    ];
    let (cyclic, event) = same(HALL, &inputs, 120 * S, 12 * 3600 * S);
    assert_eq!(cyclic, 1201);
    assert!(event < 40, "{event} scans");
}

#[test]
fn edges_counters_and_pulses_give_identical_calls() {
    let mut inputs = Vec::new();
    for k in 0..5 {
        inputs.push(input(
            k * 3 * S + 250 * MS + k,
            "binary_sensor.button",
            "on",
        ));
        inputs.push(input(k * 3 * S + 550 * MS, "binary_sensor.button", "off"));
    }
    inputs.push(input(17 * S, "binary_sensor.reset", "on"));
    inputs.push(input(17 * S + 50 * MS, "binary_sensor.reset", "off"));
    let (cyclic, event) = same(PRESSES, &inputs, 30 * S, 0);
    assert!(event * 5 < cyclic, "{event} of {cyclic} scans");
}

#[test]
fn time_of_day_gives_identical_calls() {
    // 21:58 to 22:03 and the door opening before and after 22:00.
    let inputs = [
        input(30 * S, "binary_sensor.door", "on"),
        input(40 * S, "binary_sensor.door", "off"),
        input(200 * S + 1, "binary_sensor.door", "on"),
        input(210 * S, "binary_sensor.door", "off"),
    ];
    let tod0 = 21 * 3600 * S + 58 * 60 * S;
    let (cyclic, event) = same(NIGHT, &inputs, 300 * S, tod0);
    assert!(event < 30, "{event} of {cyclic} scans");
    // And across 06:00, when the latch resets.
    let inputs = [input(10 * S, "binary_sensor.door", "on")];
    same(NIGHT, &inputs, 120 * S, 6 * 3600 * S - 60 * S);
}

#[test]
fn globals_reach_earlier_programs_on_the_next_tick() {
    let inputs = [
        input(333 * MS, "binary_sensor.b", "on"),
        input(2 * S, "binary_sensor.b", "off"),
        input(3 * S + 450 * MS, "binary_sensor.b", "on"),
        input(3 * S + 800 * MS, "binary_sensor.b", "off"), // shorter than the 500 ms delay
    ];
    let (cyclic, event) = same(GLOBALS, &inputs, 10 * S, 0);
    assert!(event * 4 < cyclic, "{event} of {cyclic} scans");
}

#[test]
fn random_inputs_give_identical_calls() {
    for seed in 1..=40 {
        let hall = random_inputs(
            seed,
            &["binary_sensor.motion", "binary_sensor.dark"],
            60,
            300 * S,
            0,
        );
        same(HALL, &hall, 300 * S, 0);
        let presses = random_inputs(
            seed,
            &["binary_sensor.button", "binary_sensor.reset"],
            80,
            120 * S,
            0,
        );
        same(PRESSES, &presses, 120 * S, 0);
        let night = random_inputs(seed, &["binary_sensor.door"], 30, 600 * S, 0);
        same(NIGHT, &night, 600 * S, 21 * 3600 * S + 55 * 60 * S);
        let globals = random_inputs(seed, &["binary_sensor.b"], 40, 60 * S, 0);
        same(GLOBALS, &globals, 60 * S, 0);
    }
}

#[test]
fn programs_that_never_rest_scan_every_cycle() {
    let src = r#"
        PROGRAM Blink
        VAR_OUTPUT o : BOOL; {entity 'switch.o'} END_VAR
        VAR n : INT; END_VAR
        n := n + 1;
        o := (n MOD 10) < 5;
        END_PROGRAM
    "#;
    let (cyclic, event) = same(src, &[], 5 * S, 0);
    assert_eq!(event, cyclic);
    let run = simulate(src, EventMode::Exact, &[], 5 * S, 0);
    let ev = &run.monitor[0]["instances"][0]["events"];
    assert_eq!(ev["mode"], "exact");
    assert_eq!(ev["restless"], "`n` changes on every scan");
}

#[test]
fn programs_that_read_elapsed_time_stay_cyclic() {
    let src = r#"
        PROGRAM Ramp
        VAR_INPUT go : BOOL; {entity 'binary_sensor.go'} END_VAR
        VAR_OUTPUT half : BOOL; {entity 'switch.half'} END_VAR
        VAR t : TON; END_VAR
        t(IN := go, PT := T#10s);
        half := t.ET >= T#5s;
        END_PROGRAM
    "#;
    let inputs = [input(S, "binary_sensor.go", "on")];
    let (cyclic, event) = same(src, &inputs, 20 * S, 0);
    assert_eq!(event, cyclic);
    let run = simulate(src, EventMode::Exact, &inputs, S, 0);
    let ev = &run.monitor[0]["instances"][0]["events"];
    assert_eq!(ev["mode"], "off");
    assert_eq!(ev["requested"], "exact");
    let why = ev["blockers"][0].as_str().unwrap();
    assert!(
        why.starts_with("line 7:") && why.contains("elapsed time"),
        "{why}"
    );
}

#[test]
fn time_compared_with_a_variable_stays_cyclic() {
    let src = r#"
        PROGRAM Wake
        VAR_OUTPUT o : BOOL; {entity 'switch.o'} END_VAR
        VAR at : TOD := TOD#07:00:00; END_VAR
        o := NOW_TOD() >= at;
        END_PROGRAM
    "#;
    let unit = compile_st(src, &Options::default()).unwrap();
    assert_eq!(unit.instances[0].code.event_blockers.len(), 1);
    assert!(unit.instances[0].code.event_blockers[0].contains("fixed time"));
}

#[test]
fn the_events_pragma_chooses_per_program() {
    let src = r#"
        {events 'off'}
        PROGRAM P
        VAR_INPUT a : BOOL; {entity 'binary_sensor.a'} END_VAR
        VAR_OUTPUT o : BOOL; {entity 'switch.o'} END_VAR
        o := a;
        END_PROGRAM
    "#;
    let run = simulate(
        src,
        EventMode::Exact,
        &[input(S, "binary_sensor.a", "on")],
        3 * S,
        0,
    );
    assert_eq!(run.scans, 31);
    assert_eq!(run.monitor[0]["instances"][0]["events"]["mode"], "off");
    let bad = compile_st(
        "{events 'sometimes'} PROGRAM P END_PROGRAM",
        &Options::default(),
    );
    assert!(bad.unwrap_err().to_string().contains("events 'exact'"));
}

#[test]
fn fast_mode_reacts_at_once_with_the_same_sequence() {
    // Inputs that stay put for longer than the cycle: the same calls in the same order, each
    // as soon as the input changes instead of on the next tick.
    for seed in 1..=20 {
        let inputs = random_inputs(
            seed,
            &["binary_sensor.motion", "binary_sensor.dark"],
            40,
            300 * S,
            300 * MS,
        );
        let cyclic = simulate(HALL, EventMode::Off, &inputs, 300 * S, 0);
        let fast = simulate(HALL, EventMode::Fast, &inputs, 300 * S, 0);
        let calls = |r: &Run| r.calls.iter().map(|c| c.1.clone()).collect::<Vec<_>>();
        assert_eq!(calls(&fast), calls(&cyclic), "seed {seed}");
        for (f, c) in fast.calls.iter().zip(&cyclic.calls) {
            assert!(
                f.0 <= c.0 && c.0 - f.0 < 100 * MS,
                "seed {seed}: {f:?} vs {c:?}"
            );
        }
    }
}
