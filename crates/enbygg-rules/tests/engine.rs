//! Structured Text programs run through the engine.

use enbygg_rules::value::Value;
use enbygg_rules::{Command, Engine, EntityValue, Options, Status, WallClock, compile_st};

const S: i64 = 1_000_000;
const MIN: i64 = 60 * S;

fn engine(src: &str) -> Engine {
    let mut e = Engine::new();
    e.load(
        "t",
        compile_st(src, &Options::default()).unwrap_or_else(|err| panic!("{err}")),
        0,
    );
    e
}

fn set(e: &mut Engine, id: &str, state: &str) {
    e.set_entity(
        id,
        Some(EntityValue {
            state: state.into(),
            ..Default::default()
        }),
    );
}

fn run(e: &mut Engine, now: i64) -> Vec<String> {
    run_at(
        e,
        now,
        WallClock {
            tod: 12 * 3600 * S,
            weekday: 3,
        },
    )
}

fn run_at(e: &mut Engine, now: i64, clock: WallClock) -> Vec<String> {
    e.run(now, clock, 0)
        .into_iter()
        .map(|Command { request: r, .. }| {
            let data = if r.data.is_empty() {
                String::new()
            } else {
                format!(" {}", serde_json::Value::Object(r.data))
            };
            format!(
                "{}.{} {}{data}",
                r.domain,
                r.service,
                r.entity_id.unwrap_or_default()
            )
        })
        .collect()
}

const HALLWAY: &str = r#"
{task 'on_change'}
PROGRAM HallwayLight
VAR_INPUT
  motion   : BOOL; {entity 'binary_sensor.hallway_motion'}
  sun_down : BOOL; {entity 'sun.sun' is 'below_horizon'}
END_VAR
VAR_OUTPUT
  lamp : BOOL; {entity 'light.hallway' brightness_pct := 60}
END_VAR
VAR
  off_delay : TOF;
END_VAR
off_delay(IN := motion AND sun_down, PT := T#5m);
lamp := off_delay.Q;
END_PROGRAM
"#;

#[test]
fn on_change_program_with_off_delay() {
    let mut e = engine(HALLWAY);
    set(&mut e, "sun.sun", "below_horizon");
    set(&mut e, "light.hallway", "off");
    assert!(run(&mut e, 0).is_empty());
    assert_eq!(e.next_deadline(), None, "nothing running: no polling");

    set(&mut e, "binary_sensor.hallway_motion", "on");
    assert_eq!(
        run(&mut e, 10 * S),
        ["light.turn_on light.hallway {\"brightness_pct\":60}"]
    );
    set(&mut e, "binary_sensor.hallway_motion", "off");
    assert!(run(&mut e, 20 * S).is_empty());
    // The off delay is a deadline, exactly 5 minutes after motion stopped.
    assert_eq!(e.next_deadline(), Some(20 * S + 5 * MIN));
    assert!(run(&mut e, 20 * S + 5 * MIN - 1).is_empty());
    assert_eq!(
        run(&mut e, 20 * S + 5 * MIN),
        ["light.turn_off light.hallway"]
    );
    assert_eq!(e.next_deadline(), None);
}

#[test]
fn restart_does_not_switch_things_off() {
    let mut e = engine(HALLWAY);
    set(&mut e, "light.hallway", "on");
    // lamp is FALSE on the first scan, but the light stays as it is.
    assert!(run(&mut e, 0).is_empty());
}

#[test]
fn cyclic_task_runs_every_interval_and_skips_missed_cycles() {
    let src = r#"
        PROGRAM Count
        VAR n : DINT; END_VAR
        n := n + 1;
        END_PROGRAM
        CONFIGURATION c
          TASK fast (INTERVAL := T#100ms, PRIORITY := 1);
          PROGRAM count WITH fast : Count;
        END_CONFIGURATION
    "#;
    let mut e = engine(src);
    run(&mut e, 0);
    assert_eq!(e.next_deadline(), Some(100_000));
    run(&mut e, 100_000);
    run(&mut e, 150_000); // not due
    assert_eq!(e.var("t/count/n"), Some(Value::Int(2)));
    // A 1 s stall: one cycle runs, the 9 missed ones are counted as overruns.
    run(&mut e, 1_200_000);
    assert_eq!(e.var("t/count/n"), Some(Value::Int(3)));
    assert_eq!(e.next_deadline(), Some(1_300_000));
    assert_eq!(e.instances()[0].overruns, 10);
}

#[test]
fn priorities_and_event_tasks() {
    let src = r#"
        VAR_GLOBAL go : BOOL; order : STRING; END_VAR
        PROGRAM Low VAR_EXTERNAL order : STRING; END_VAR order := CONCAT(order, 'L'); END_PROGRAM
        PROGRAM High VAR_EXTERNAL order : STRING; go : BOOL; END_VAR
          order := CONCAT(order, 'H'); go := TRUE;
        END_PROGRAM
        PROGRAM OnGo VAR_EXTERNAL order : STRING; END_VAR order := CONCAT(order, 'E'); END_PROGRAM
        CONFIGURATION c
          TASK slow (INTERVAL := T#1s, PRIORITY := 5);
          TASK quick (INTERVAL := T#1s, PRIORITY := 1);
          TASK ev (SINGLE := go, PRIORITY := 0);
          PROGRAM low WITH slow : Low;
          PROGRAM high WITH quick : High;
          PROGRAM ongo WITH ev : OnGo;
        END_CONFIGURATION
    "#;
    let mut e = engine(src);
    run(&mut e, 0);
    // Priority 1 before 5; the event task runs once on the rising edge of `go`.
    assert_eq!(e.var("t//order"), Some(Value::Str("HLE".into())));
    run(&mut e, S);
    assert_eq!(e.var("t//order"), Some(Value::Str("HLEHL".into())));
}

#[test]
fn runtime_errors_stop_only_that_program() {
    let src = r#"
        {task 'cyclic'} PROGRAM Bad VAR d : INT; x : INT; END_VAR x := 10 / d; END_PROGRAM
        {task 'cyclic'} PROGRAM Loop WHILE TRUE DO ; END_WHILE END_PROGRAM
        {task 'cyclic'} PROGRAM Good VAR n : INT; END_VAR n := n + 1; END_PROGRAM
    "#;
    let mut e = engine(src);
    run(&mut e, 0);
    run(&mut e, 100_000);
    let Some(Status::Faulted(f)) = e.status("t/Bad") else {
        panic!()
    };
    assert_eq!((f.line, f.message.as_str()), (2, "division by zero"));
    let Some(Status::Faulted(f)) = e.status("t/Loop") else {
        panic!()
    };
    assert!(f.message.contains("watchdog"), "{f}");
    assert_eq!(e.var("t/Good/n"), Some(Value::Int(2)));
}

#[test]
fn online_change_keeps_running_timers() {
    let v1 = "{task 'on_change'} PROGRAM P VAR_INPUT go : BOOL; {entity 'input_boolean.go'} END_VAR \
              VAR t : TON; END_VAR t(IN := go, PT := T#10s); END_PROGRAM";
    let mut e = engine(v1);
    set(&mut e, "input_boolean.go", "on");
    run(&mut e, 0);
    run(&mut e, 4 * S);
    // New version: adds a variable; the timer keeps its start time.
    let v2 = "{task 'on_change'} PROGRAM P VAR_INPUT go : BOOL; {entity 'input_boolean.go'} END_VAR \
              VAR t : TON; done : BOOL; END_VAR t(IN := go, PT := T#10s); done := t.Q; END_PROGRAM";
    e.load("t", compile_st(v2, &Options::default()).unwrap(), 4 * S);
    run(&mut e, 5 * S);
    assert_eq!(e.var("t/P/t.ET"), Some(Value::Time(5 * S)));
    assert_eq!(e.next_deadline(), Some(10 * S));
    run(&mut e, 10 * S);
    assert_eq!(e.var("t/P/done"), Some(Value::Bool(true)));
}

#[test]
fn functions_blocks_arrays_and_loops() {
    let src = r#"
        FUNCTION Clamp : REAL
        VAR_INPUT x : REAL; lo : REAL := 0.0; hi : REAL := 100.0; END_VAR
          Clamp := MIN(MAX(x, lo), hi);
        END_FUNCTION

        FUNCTION_BLOCK Average
        VAR_INPUT sample : REAL; END_VAR
        VAR_OUTPUT avg : REAL; END_VAR
        VAR buf : ARRAY[0..3] OF REAL; i : INT; n : INT; k : INT; sum : REAL; END_VAR
          buf[i] := sample;
          i := (i + 1) MOD 4;
          IF n < 4 THEN n := n + 1; END_IF;
          sum := 0.0;
          FOR k := 0 TO 3 DO
            IF k >= n THEN EXIT; END_IF;
            sum := sum + buf[k];
          END_FOR;
          avg := sum / INT_TO_REAL(n);
        END_FUNCTION_BLOCK

        {task 'cyclic'}
        PROGRAM Main
        VAR a : Average; out : REAL; level : STRING; step : INT; k : INT; END_VAR
          step := step + 1;
          a(sample := Clamp(x := INT_TO_REAL(step * 50)));
          out := a.avg;
          CASE REAL_TO_INT(out) OF
            0..49: level := 'low';
            50, 60..80, 75: level := 'mid';
          ELSE
            level := 'high';
          END_CASE;
        END_PROGRAM
    "#;
    let mut e = engine(src);
    for i in 0..3 {
        run(&mut e, i * 100_000);
    }
    // Samples 50, 100, 100 (clamped): average 83.33.
    let Some(Value::Real(avg)) = e.var("t/Main/out") else {
        panic!()
    };
    assert!((avg - 83.333).abs() < 0.01, "{avg}");
    assert_eq!(e.var("t/Main/level"), Some(Value::Str("high".into())));
}

#[test]
fn time_of_day_wakes_on_change_programs() {
    let src = r#"
        {task 'on_change'}
        PROGRAM Night
        VAR night : BOOL; {entity 'light.porch'} END_VAR
          night := NOW_TOD() >= TOD#22:00 OR NOW_TOD() < TOD#06:30;
        END_PROGRAM
    "#;
    let mut e = engine(src);
    let at = |h: i64, m: i64| WallClock {
        tod: (h * 60 + m) * MIN,
        weekday: 1,
    };
    assert!(run_at(&mut e, 0, at(21, 0)).is_empty());
    // Next wake: 22:00, one hour later.
    assert_eq!(e.next_deadline(), Some(60 * MIN));
    assert_eq!(
        run_at(&mut e, 60 * MIN, at(22, 0)),
        ["light.turn_on light.porch"]
    );
    assert_eq!(
        e.next_deadline(),
        Some(60 * MIN + 2 * 60 * MIN),
        "then midnight"
    );
}

#[test]
fn retain_survives_a_restart() {
    let src = "{task 'cyclic'} PROGRAM P VAR RETAIN runs : DINT; END_VAR VAR n : DINT; END_VAR \
               runs := runs + 1; n := n + 1; END_PROGRAM";
    let mut e = engine(src);
    run(&mut e, 0);
    run(&mut e, 100_000);
    let saved = e.retained();
    let mut e2 = Engine::new();
    e2.set_retained(saved);
    e2.load("t", compile_st(src, &Options::default()).unwrap(), 0);
    run(&mut e2, 0);
    assert_eq!(e2.var("t/P/runs"), Some(Value::Int(3)));
    assert_eq!(e2.var("t/P/n"), Some(Value::Int(1)));
}

/// `{entity '…' known}` tells a missing or offline entity from a real value.
#[test]
fn known_binding_tells_offline_from_a_value() {
    let mut e = engine(
        "PROGRAM P VAR k : BOOL; {entity 'sensor.t' known} v : LREAL; {entity 'sensor.t'} END_VAR END_PROGRAM",
    );
    run(&mut e, 0);
    assert_eq!(e.var("t/P/k"), Some(Value::Bool(false)), "missing");
    set(&mut e, "sensor.t", "21.5");
    run(&mut e, S);
    assert_eq!(e.var("t/P/k"), Some(Value::Bool(true)));
    set(&mut e, "sensor.t", "unavailable");
    run(&mut e, 2 * S);
    assert_eq!(e.var("t/P/k"), Some(Value::Bool(false)), "offline");
    assert_eq!(
        e.var("t/P/v"),
        Some(Value::Real(21.5)),
        "keeps the last value"
    );
}

#[test]
fn compile_errors_point_at_the_problem() {
    let cases = [
        (
            "PROGRAM P VAR x : INT; END_VAR x := 1.5; END_PROGRAM",
            "expected INT",
        ),
        (
            "PROGRAM P VAR x : INT; END_VAR y := 1; END_PROGRAM",
            "unknown variable `y`",
        ),
        (
            "PROGRAM P VAR motion : BOOL; END_VAR IF motoin THEN END_IF END_PROGRAM",
            "did you mean `motion`",
        ),
        (
            "PROGRAM P VAR t : TON; END_VAR t(IN := TRUE, PT := 5); END_PROGRAM",
            "expected TIME",
        ),
        (
            "PROGRAM P VAR t : TON; END_VAR t(IN := TRUE, X := 1); END_PROGRAM",
            "TON has no `X`",
        ),
        (
            "PROGRAM P VAR t : TON; END_VAR t.Q := TRUE; END_PROGRAM",
            "output",
        ),
        (
            "PROGRAM P VAR x : DINT; y : INT; END_VAR y := x; END_PROGRAM",
            "DINT_TO_INT",
        ),
        (
            "PROGRAM P VAR x : BOOL; {entity 'nope'} END_VAR END_PROGRAM",
            "not a valid entity id",
        ),
        (
            "FUNCTION F : INT F := F(); END_FUNCTION PROGRAM P VAR x : INT; END_VAR x := F(); END_PROGRAM",
            "recursion",
        ),
        (
            "PROGRAM P VAR k : INT; {entity 'sensor.t' known} END_VAR END_PROGRAM",
            "`known` needs a BOOL",
        ),
        (
            "PROGRAM P VAR k : BOOL; {entity 'sensor.t' known} END_VAR k := TRUE; END_PROGRAM",
            "read only",
        ),
        (
            "PROGRAM P VAR k : BOOL; {entity 'sensor.t' knwon} END_VAR END_PROGRAM",
            "did you mean `known`",
        ),
    ];
    for (src, want) in cases {
        let e = compile_st(src, &Options::default()).unwrap_err();
        assert!(e.message.contains(want), "{src}\n→ {e}");
    }
}

#[test]
fn online_write_like_a_plc_ide() {
    let mut e = engine(
        r#"
{task 'on_change'}
PROGRAM Manual
VAR_INPUT
  motion : BOOL; {entity 'binary_sensor.hallway_motion'}
END_VAR
VAR_OUTPUT
  lamp : BOOL; {entity 'light.hallway'}
END_VAR
VAR
  override : BOOL;
  level : INT := 3;
  delay : TIME := T#5s;
  start : TOD := TOD#07:00;
END_VAR
lamp := motion OR override;
END_PROGRAM
"#,
    );
    set(&mut e, "light.hallway", "off");
    set(&mut e, "binary_sensor.hallway_motion", "off");
    assert!(run(&mut e, 0).is_empty());

    // Writing an internal variable runs the program at once with the new value.
    let w = |e: &mut Engine, var: &str, v: serde_json::Value| {
        e.write_var(&format!("t/Manual/{var}"), &v)
    };
    assert_eq!(w(&mut e, "override", true.into()), Ok(true.into()));
    assert_eq!(run(&mut e, S), ["light.turn_on light.hallway"]);
    assert_eq!(w(&mut e, "override", "FALSE".into()), Ok(false.into()));
    assert_eq!(run(&mut e, 2 * S), ["light.turn_off light.hallway"]);

    // Values are typed the way the declaration says.
    assert_eq!(w(&mut e, "level", "16#10".into()), Ok(16.into()));
    assert_eq!(
        w(&mut e, "level", 70000.into()),
        Ok(4464.into()),
        "INT wraps at 16 bits"
    );
    assert!(w(&mut e, "level", "many".into()).is_err());
    w(&mut e, "delay", "T#1m30s".into()).unwrap();
    assert_eq!(e.var("t/Manual/delay"), Some(Value::Time(90 * S)));
    w(&mut e, "delay", "250ms".into()).unwrap();
    assert_eq!(e.var("t/Manual/delay"), Some(Value::Time(S / 4)));
    w(&mut e, "start", "TOD#22:15".into()).unwrap();
    assert_eq!(
        e.var("t/Manual/start"),
        Some(Value::Time((22 * 60 + 15) * MIN))
    );
    assert!(w(&mut e, "start", "25:00".into()).is_err());

    // Inputs and outputs follow their entities: writing them would be undone at once.
    assert!(
        w(&mut e, "motion", true.into())
            .unwrap_err()
            .contains("tied to an entity")
    );
    assert!(
        w(&mut e, "lamp", true.into())
            .unwrap_err()
            .contains("tied to an entity")
    );
    assert!(w(&mut e, "nothing", true.into()).is_err());
    assert!(e.write_var("t/Other/override", &true.into()).is_err());

    // The monitor tells the page each variable's type.
    let m = e.monitor();
    assert_eq!(m[0]["instances"][0]["types"]["delay"], "TIME");
    assert_eq!(m[0]["instances"][0]["key"], "t/Manual");
}

#[test]
fn direct_addresses_are_node_io() {
    // A pump on %QX0.0 runs while the level on %IW0 is under 40, unless the stop button on
    // %IX0.1 is pressed; a cyclic task, as on a PLC node.
    let mut e = engine(
        "PROGRAM Pump
         VAR stop AT %IX0.1 : BOOL; level AT %IW0 : INT; pump AT %QX0.0 : BOOL;
             speed AT %QW1 : INT; END_VAR
         pump := level < 40 AND NOT stop;
         speed := 100 - level;
         END_PROGRAM
         CONFIGURATION c RESOURCE r ON PLC
           TASK t (INTERVAL := T#100ms, PRIORITY := 1);
           PROGRAM p WITH t : Pump;
         END_RESOURCE END_CONFIGURATION",
    );
    set(&mut e, "io.ix0_1", "off");
    set(&mut e, "io.iw0", "20");
    let out = run(&mut e, 0);
    assert!(out.contains(&"io.turn_on io.qx0_0".to_string()), "{out:?}");
    assert!(
        out.contains(&r#"io.set_value io.qw1 {"value":80}"#.to_string()),
        "{out:?}"
    );
    set(&mut e, "io.ix0_1", "on");
    let out = run(&mut e, 100_000);
    assert_eq!(out, vec!["io.turn_off io.qx0_0".to_string()]);
}
