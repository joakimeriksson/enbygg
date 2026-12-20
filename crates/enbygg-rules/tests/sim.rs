//! The simulator: programs run against simulated devices on their own clock.

use std::collections::BTreeMap;

use enbygg_rules::sim::{SimInput, SimSetup, bound_entities, shown_entities, simulate};
use enbygg_rules::{EntityValue, Options, compile_st};

const S: i64 = 1_000_000;

const MOTION: &str = r#"
PROGRAM Motion
VAR_INPUT motion : BOOL; {entity 'binary_sensor.motion'} END_VAR
VAR_OUTPUT lamp : BOOL; {entity 'light.hall' brightness_pct := 40} END_VAR
VAR hold : TOF; END_VAR
hold(IN := motion, PT := T#5m);
lamp := hold.Q;
END_PROGRAM
"#;

fn input(t: i64, entity: &str, state: &str) -> SimInput {
    SimInput {
        t,
        entity: entity.into(),
        state: state.into(),
    }
}

#[test]
fn a_motion_light_turns_on_and_off_after_the_delay() {
    let unit = compile_st(MOTION, &Options::default()).unwrap();
    assert_eq!(
        bound_entities(&unit),
        (
            vec!["binary_sensor.motion".to_string()],
            vec!["light.hall".to_string()]
        )
    );
    let setup = SimSetup {
        start_tod: 20 * 3600 * S,
        weekday: 5,
        inputs: vec![
            input(10 * S, "binary_sensor.motion", "on"),
            input(40 * S, "binary_sensor.motion", "off"),
        ],
        until: 10 * 60 * S,
        ..Default::default()
    };
    let r = simulate(unit, &setup);
    let calls: Vec<(i64, &str)> = r.calls.iter().map(|c| (c.0 / S, c.1.as_str())).collect();
    // On at the next 100 ms tick after the motion, off 5 minutes after it stopped.
    assert_eq!(calls, vec![(10, "light.turn_on"), (340, "light.turn_off")]);
    assert_eq!(r.calls[0].3["brightness_pct"], 40);
    assert_eq!(r.states["light.hall"], "off");
    // The simulated light followed the calls.
    let lamp: Vec<(i64, &str)> = r
        .changes
        .iter()
        .filter(|c| c.1 == "light.hall")
        .map(|c| (c.0 / S, c.2.as_str()))
        .collect();
    assert_eq!(lamp, vec![(10, "on"), (340, "off")]);
    // Event-driven: a handful of scans instead of 6,000.
    assert!(r.scans < 20, "{} scans", r.scans);
}

#[test]
fn initial_states_count_and_the_clock_follows_the_start() {
    let src = r#"
        PROGRAM Night
        VAR_OUTPUT o : BOOL; {entity 'switch.o'} END_VAR
        o := NOW_TOD() >= TOD#22:00:00;
        END_PROGRAM
    "#;
    let unit = compile_st(src, &Options::default()).unwrap();
    let mut initial = BTreeMap::new();
    initial.insert(
        "switch.o".to_string(),
        EntityValue {
            state: "off".into(),
            ..Default::default()
        },
    );
    let setup = SimSetup {
        start_tod: 21 * 3600 * S + 59 * 60 * S,
        weekday: 1,
        initial,
        until: 3 * 60 * S,
        ..Default::default()
    };
    let r = simulate(unit, &setup);
    let calls: Vec<(i64, &str)> = r.calls.iter().map(|c| (c.0 / S, c.1.as_str())).collect();
    assert_eq!(calls, vec![(60, "switch.turn_on")]);
}

#[test]
fn easy_rules_style_programs_that_read_their_own_output_settle() {
    // A toggle that reads the light it controls: the simulated light reports back, and the
    // program does not run away.
    let src = r#"
        {task 'on_change'}
        PROGRAM Toggle
        VAR_INPUT button : BOOL; {entity 'binary_sensor.button'}
                  lit : BOOL; {entity 'light.lamp'} END_VAR
        VAR edge : R_TRIG; END_VAR
        edge(CLK := button);
        IF edge.Q THEN CALL_SERVICE('light.toggle', 'light.lamp'); END_IF;
        END_PROGRAM
    "#;
    let unit = compile_st(src, &Options::default()).unwrap();
    let setup = SimSetup {
        inputs: vec![
            input(S, "binary_sensor.button", "on"),
            input(2 * S, "binary_sensor.button", "off"),
            input(3 * S, "binary_sensor.button", "on"),
        ],
        until: 5 * S,
        ..Default::default()
    };
    let r = simulate(unit, &setup);
    assert_eq!(r.calls.len(), 2);
    assert_eq!(r.states["light.lamp"], "off");
}

#[test]
fn devices_named_in_service_calls_are_shown_and_follow_the_calls() {
    let src = r#"
PROGRAM Shower
VAR_INPUT door : BOOL; {entity 'binary_sensor.front_door'} END_VAR
VAR edge : R_TRIG; END_VAR
edge(CLK := door);
IF edge.Q THEN
  CALL_SERVICE('select.select_option', 'select.fan_level', '{"option": "High"}');
  NOTIFY('phone', 'Door');
END_IF;
END_PROGRAM
"#;
    let unit = compile_st(src, &Options::default()).unwrap();
    // The service name looks like an entity id too: only real devices count.
    let known = |id: &str| matches!(id, "binary_sensor.front_door" | "select.fan_level");
    assert_eq!(
        shown_entities(&unit, known),
        (
            vec!["binary_sensor.front_door".to_string()],
            vec!["select.fan_level".to_string()]
        )
    );
    let mut initial = BTreeMap::new();
    for (id, state) in [
        ("binary_sensor.front_door", "off"),
        ("select.fan_level", "Normal"),
    ] {
        initial.insert(
            id.to_string(),
            EntityValue {
                state: state.into(),
                ..Default::default()
            },
        );
    }
    let setup = SimSetup {
        initial,
        inputs: vec![input(5 * S, "binary_sensor.front_door", "on")],
        until: 60 * S,
        ..Default::default()
    };
    let r = simulate(unit, &setup);
    assert_eq!(r.states["select.fan_level"], "High");
    assert!(
        r.changes
            .iter()
            .any(|c| c.1 == "select.fan_level" && c.2 == "High"),
        "{:?}",
        r.changes
    );
}
