use enbygg_rules::{
    Command, Engine, EntityValue, Options, SourceCompiler, WallClock, World, WorldEntity,
};

use super::*;

const S: i64 = 1_000_000;
const MIN: i64 = 60 * S;
const H: i64 = 60 * MIN;

fn world() -> World {
    let e = |id: &str, name: &str, class: Option<&str>, state: &str| WorldEntity {
        entity_id: id.into(),
        name: Some(name.into()),
        device_class: class.map(str::to_string),
        state: state.into(),
        area: None,
        options: Vec::new(),
    };
    World {
        entities: vec![
            e("light.kitchen_ceiling", "Kitchen Ceiling", None, "off"),
            e("light.living_room_lamp", "Living Room Lamp", None, "off"),
            e("light.hallway", "Hallway", None, "off"),
            e("switch.coffee_maker", "Coffee Maker", None, "off"),
            e(
                "sensor.outdoor_temperature",
                "Outdoor Temperature",
                Some("temperature"),
                "4.0",
            ),
            e(
                "sensor.living_room_humidity",
                "Living Room Humidity",
                Some("humidity"),
                "45",
            ),
            e(
                "binary_sensor.front_door",
                "Front Door",
                Some("door"),
                "off",
            ),
            e(
                "binary_sensor.hallway_motion",
                "Hallway Motion",
                Some("motion"),
                "off",
            ),
            e("sun.sun", "Sun", None, "below_horizon"),
            e("person.anna", "Anna", None, "home"),
        ],
    }
}

struct Home {
    engine: Engine,
    now: i64,
    clock: WallClock,
}

impl Home {
    fn new(src: &str) -> Self {
        Self::new_at(
            src,
            WallClock {
                tod: 12 * H,
                weekday: 3,
            },
        )
    }

    fn new_at(src: &str, clock: WallClock) -> Self {
        let w = world();
        let c = DslCompiler
            .compile(src, &w, &Options::default())
            .unwrap_or_else(|e| panic!("{e}\n{}", translate(src, &w).unwrap_or_default()));
        assert!(c.skipped.is_empty(), "{:?}", c.skipped);
        let unit = c.unit;
        let mut engine = Engine::new();
        for e in &w.entities {
            engine.set_entity(
                &e.entity_id,
                Some(EntityValue {
                    state: e.state.clone(),
                    ..Default::default()
                }),
            );
        }
        engine.load("test.rules", unit, 0);
        let mut h = Self {
            engine,
            now: 0,
            clock,
        };
        assert!(h.step(0).is_empty(), "nothing happens on start");
        h
    }

    fn set(&mut self, id: &str, state: &str) -> Vec<String> {
        self.engine.set_entity(
            id,
            Some(EntityValue {
                state: state.into(),
                ..Default::default()
            }),
        );
        self.step(0)
    }

    /// Advance time by `dt`, running every deadline on the way.
    fn step(&mut self, dt: i64) -> Vec<String> {
        let end = self.now + dt;
        let mut out = Vec::new();
        loop {
            let next = self.engine.next_deadline().filter(|d| *d <= end);
            let t = next.unwrap_or(end).max(self.now);
            self.clock.tod = (self.clock.tod + (t - self.now)).rem_euclid(24 * H);
            self.now = t;
            out.extend(
                self.engine
                    .run(self.now, self.clock, 0)
                    .into_iter()
                    .map(fmt),
            );
            if next.is_none() {
                return out;
            }
        }
    }
}

fn fmt(c: Command) -> String {
    let r = c.request;
    let mut parts = vec![format!("{}.{}", r.domain, r.service)];
    parts.extend(r.entity_id);
    if !r.data.is_empty() {
        parts.push(serde_json::Value::Object(r.data).to_string());
    }
    parts.join(" ")
}

#[test]
fn while_rule_with_keep() {
    let mut h = Home::new(
        "rule \"Hallway at night\"\n\
         while motion in hallway and sun is down\n  hallway light on at 60%\n  keep 5 min after\n",
    );
    assert_eq!(
        h.set("binary_sensor.hallway_motion", "on"),
        ["light.turn_on light.hallway {\"brightness_pct\":60}"]
    );
    assert!(h.set("binary_sensor.hallway_motion", "off").is_empty());
    assert!(h.step(4 * MIN).is_empty());
    assert_eq!(h.step(MIN), ["light.turn_off light.hallway"]);
    // In daylight nothing happens.
    h.set("sun.sun", "above_horizon");
    assert!(h.set("binary_sensor.hallway_motion", "on").is_empty());
}

#[test]
fn notifications_can_be_urgent() {
    let mut h =
        Home::new("when front door opens\n  notify phone urgent \"Door! It's open, 100% $sure\"\n");
    let calls = h.set("binary_sensor.front_door", "on");
    assert_eq!(calls.len(), 1);
    let (service, data) = calls[0].split_once(' ').unwrap();
    assert_eq!(service, "notify.phone");
    let data: serde_json::Value = serde_json::from_str(data).unwrap();
    assert_eq!(data["data"]["priority"], "urgent");
    assert_eq!(data["message"], "Door! It's open, 100% $sure");

    // Without a target, `urgent` is the priority, not a notifier called "urgent".
    let mut h = Home::new("when front door opens\n  notify quietly \"Door\"\n");
    let calls = h.set("binary_sensor.front_door", "on");
    assert!(calls[0].starts_with("notify.notify "), "{calls:?}");
    assert!(calls[0].contains("\"priority\":\"low\""), "{calls:?}");
}

#[test]
fn when_rule_with_condition_and_notification() {
    let mut h =
        Home::new("when front door opens and nobody home\n  notify phone \"Front door opened!\"\n");
    assert!(
        h.set("binary_sensor.front_door", "on").is_empty(),
        "Anna is home"
    );
    h.set("binary_sensor.front_door", "off");
    h.set("person.anna", "not_home");
    // Leaving with the door open would not count: the trigger is the door opening.
    assert_eq!(
        h.set("binary_sensor.front_door", "on"),
        ["notify.phone {\"message\":\"Front door opened!\"}"]
    );
}

#[test]
fn nothing_fires_on_start_even_if_true() {
    let src = "when front door opens\n  notify \"open\"\n";
    let w = world();
    let unit = DslCompiler
        .compile(src, &w, &Options::default())
        .unwrap()
        .unit;
    let mut e = Engine::new();
    e.set_entity(
        "binary_sensor.front_door",
        Some(EntityValue {
            state: "on".into(),
            ..Default::default()
        }),
    );
    e.load("t", unit, 0);
    assert!(e.run(0, WallClock::default(), 0).is_empty());
}

#[test]
fn morning_schedule_with_timed_switch() {
    let mut h = Home::new_at(
        "at 07:00 on weekdays\n  kitchen ceiling on at 30%, warm\n  coffee maker on for 20 min\n",
        WallClock {
            tod: 6 * H,
            weekday: 2,
        },
    );
    let cmds = h.step(H);
    assert_eq!(
        cmds,
        [
            "switch.turn_on switch.coffee_maker",
            "light.turn_on light.kitchen_ceiling {\"brightness_pct\":30,\"color_temp_kelvin\":2700}",
        ]
    );
    assert_eq!(h.step(20 * MIN), ["switch.turn_off switch.coffee_maker"]);
    // Through the night to Saturday 07:00 (the test clock keeps the weekday): nothing on
    // a weekend.
    h.clock.weekday = 6;
    assert!(h.step(24 * H).is_empty());
}

/// A plugin connecting after the rules loaded, with the value already past the threshold, is
/// not the threshold being crossed: the rule waits for a real change.
#[test]
fn a_device_that_appears_past_the_threshold_does_not_fire() {
    let src = "when outdoor temperature goes below 0\n  notify \"Frost!\"\n";
    let w = world();
    let unit = DslCompiler
        .compile(src, &w, &Options::default())
        .unwrap()
        .unit;
    let mut e = Engine::new();
    e.load("t", unit, 0);
    let run = |e: &mut Engine, state: &str| {
        e.set_entity(
            "sensor.outdoor_temperature",
            Some(EntityValue {
                state: state.into(),
                ..Default::default()
            }),
        );
        e.run(0, WallClock::default(), 0).len()
    };
    assert_eq!(e.run(0, WallClock::default(), 0).len(), 0, "entity missing");
    assert_eq!(run(&mut e, "unavailable"), 0, "plugin not connected yet");
    assert_eq!(run(&mut e, "-3"), 0, "first real value, already below");
    assert_eq!(run(&mut e, "2"), 0);
    assert_eq!(run(&mut e, "-1"), 1, "a real crossing");
    // Above, offline, back below: it did cross while offline, so it counts.
    assert_eq!(run(&mut e, "4"), 0);
    assert_eq!(run(&mut e, "unavailable"), 0);
    assert_eq!(run(&mut e, "-2"), 1);
}

/// Starting (or saving the file) after the time doesn't run the morning rule.
#[test]
fn at_rules_do_not_run_when_started_late() {
    let mut h = Home::new_at(
        "at 07:00\n  coffee maker on\n",
        WallClock {
            tod: 10 * H,
            weekday: 3,
        },
    );
    assert!(h.step(H).is_empty());
    let until_seven_tomorrow = 24 * H - 11 * H + 7 * H;
    assert_eq!(
        h.step(until_seven_tomorrow),
        ["switch.turn_on switch.coffee_maker"]
    );
    assert!(h.step(24 * H - MIN).is_empty());
    assert_eq!(h.step(MIN), ["switch.turn_on switch.coffee_maker"]);
}

#[test]
fn numeric_conditions() {
    let mut h = Home::new("when outdoor temperature goes below 0\n  notify \"Frost!\"\n");
    assert!(h.set("sensor.outdoor_temperature", "1.5").is_empty());
    assert_eq!(
        h.set("sensor.outdoor_temperature", "-0.5"),
        ["notify.notify {\"message\":\"Frost!\"}"]
    );
    assert!(h.set("sensor.outdoor_temperature", "-2").is_empty());
    assert!(
        h.set("sensor.outdoor_temperature", "unavailable")
            .is_empty()
    );
}

#[test]
fn wait_sequences() {
    let mut h =
        Home::new("when front door opens\n  hallway light on\n  wait 2 min\n  hallway light off\n");
    assert_eq!(
        h.set("binary_sensor.front_door", "on"),
        ["light.turn_on light.hallway"]
    );
    assert!(h.step(MIN).is_empty());
    assert_eq!(h.step(MIN), ["light.turn_off light.hallway"]);
    // It can run again.
    h.set("binary_sensor.front_door", "off");
    assert_eq!(
        h.set("binary_sensor.front_door", "on"),
        ["light.turn_on light.hallway"]
    );
    assert_eq!(h.step(2 * MIN), ["light.turn_off light.hallway"]);
}

#[test]
fn every_and_held_states() {
    let mut h = Home::new("every 10 min\n  notify \"tick\"\n");
    assert!(h.step(9 * MIN).is_empty());
    assert_eq!(h.step(MIN).len(), 1);
    assert_eq!(h.step(10 * MIN).len(), 1);

    let mut h =
        Home::new("when front door has been open for 10 min\n  notify \"Close the door\"\n");
    h.set("binary_sensor.front_door", "on");
    assert!(h.step(9 * MIN).is_empty());
    assert_eq!(
        h.step(MIN),
        ["notify.notify {\"message\":\"Close the door\"}"]
    );
}

#[test]
fn time_windows_and_guards() {
    let mut h = Home::new(
        "when front door opens\n  only if between 22:00 and 06:00\n  hallway light on at 20%\n",
    );
    assert!(h.set("binary_sensor.front_door", "on").is_empty(), "noon");
    h.set("binary_sensor.front_door", "off");
    h.clock.tod = 23 * H;
    assert_eq!(h.set("binary_sensor.front_door", "on").len(), 1);
}

#[test]
fn generated_structured_text_is_readable() {
    let st = translate(
        "while motion in hallway and sun is down\n  hallway light on at 60%\n  keep 5 min after\n",
        &world(),
    )
    .unwrap();
    assert!(
        st.contains("{entity 'binary_sensor.hallway_motion'}"),
        "{st}"
    );
    assert!(
        st.contains("{entity 'light.hallway' brightness_pct := 60}"),
        "{st}"
    );
    assert!(st.contains("fire := (in1 AND NOT in2);"), "{st}");
    assert!(st.contains("keep(IN := fire, PT := T#5m);"), "{st}");
}

#[test]
fn helpful_errors() {
    let w = world();
    let cases = [
        (
            "when hallway lite turns on\n  notify \"x\"\n",
            "did you mean `hallway light`",
        ),
        ("when living room changes\n  notify \"x\"\n", "could be"),
        ("while front door opens\n  hallway light on\n", "use `when`"),
        ("when front door opens\n", "does nothing"),
        (
            "when front door opens\n  outdoor temperature on\n",
            "nothing that can be switched",
        ),
        ("  hallway light on\n", "belongs to no rule"),
        (
            "when front door opens\n  hallway light on at 150%\n",
            "0–100%",
        ),
        ("hallway light on\n", "starts with `when`"),
        (
            "while motion in hallway\n  hallway light on\nwhile front door is open\n  hallway light on\n",
            "already controlled",
        ),
    ];
    for (src, want) in cases {
        let e = translate(src, &w).unwrap_err();
        assert!(e.message.contains(want), "{src:?}\n→ {e}");
    }
    let e = translate(
        "when front door opens\n  hallway light on\n\nwhen garage door opens\n  notify \"x\"\n",
        &w,
    )
    .unwrap_err();
    assert_eq!(e.line, 4);
}

#[test]
fn areas_name_things() {
    let mut w = world();
    w.entities.push(WorldEntity {
        entity_id: "light.tradfri_bulb_3".into(),
        name: Some("TRADFRI bulb".into()),
        state: "off".into(),
        area: Some("Attic".into()),
        ..Default::default()
    });
    w.entities.push(WorldEntity {
        entity_id: "binary_sensor.stairs".into(),
        name: Some("Stairs sensor".into()),
        device_class: Some("motion".into()),
        state: "off".into(),
        area: Some("Attic".into()),
        options: Vec::new(),
    });
    let st = translate("while motion in attic\n  attic light on\n", &w).unwrap();
    assert!(st.contains("{entity 'light.tradfri_bulb_3'"), "{st}");
    assert!(st.contains("{entity 'binary_sensor.stairs'}"), "{st}");
}

/// Zigbee2MQTT names every entity of a device after the device: "Hallway motion Occupancy",
/// "Hallway motion Battery", … What the rule says about it picks the right one.
#[test]
fn what_a_condition_needs_settles_a_shared_name() {
    let mut w = world();
    w.entities
        .retain(|e| e.entity_id != "binary_sensor.hallway_motion");
    let mut add = |id: &str, name: &str, class: &str, state: &str| {
        w.entities.push(WorldEntity {
            entity_id: id.into(),
            name: Some(name.into()),
            device_class: Some(class.into()),
            state: state.into(),
            area: None,
            options: Vec::new(),
        })
    };
    add(
        "binary_sensor.hall_motion_occupancy",
        "Hall motion Occupancy",
        "motion",
        "off",
    );
    add(
        "sensor.hall_motion_battery",
        "Hall motion Battery",
        "battery",
        "87",
    );
    add(
        "sensor.hall_motion_illuminance",
        "Hall motion Illuminance",
        "illuminance",
        "40",
    );
    add("switch.kettle_plug", "Kettle plug", "outlet", "off");
    add(
        "sensor.kettle_plug_power",
        "Kettle plug Power",
        "power",
        "0",
    );

    let st = translate("while hall motion is on\n  hallway on\n", &w).unwrap();
    assert!(
        st.contains("{entity 'binary_sensor.hall_motion_occupancy'}"),
        "{st}"
    );
    let st = translate(
        "when kettle plug goes above 1000\n  notify phone \"boiling\"\n",
        &w,
    )
    .unwrap();
    assert!(st.contains("{entity 'sensor.kettle_plug_power'}"), "{st}");
    let st = translate("when kettle plug turns on\n  hallway on\n", &w).unwrap();
    assert!(st.contains("{entity 'switch.kettle_plug'}"), "{st}");
    // Still ambiguous between two numbers: say so.
    let e = translate("when hall motion goes above 50\n  hallway on\n", &w).unwrap_err();
    assert!(e.message.contains("could be"), "{}", e.message);
}

/// A home named in Swedish, as an IKEA hub reports it.
fn swedish_home() -> World {
    let e = |id: &str, name: &str, class: Option<&str>, area: &str| WorldEntity {
        entity_id: id.into(),
        name: Some(name.into()),
        device_class: class.map(str::to_string),
        state: "off".into(),
        area: Some(area.into()),
        options: Vec::new(),
    };
    World {
        entities: vec![
            e(
                "binary_sensor.fuktsensor_badrum",
                "fuktsensor - Badrum",
                Some("moisture"),
                "badrum",
            ),
            e(
                "sensor.fuktsensor_badrum_battery",
                "fuktsensor - Badrum Battery",
                Some("battery"),
                "badrum",
            ),
            e(
                "sensor.sonoff_temp_vind_temperature",
                "Sonoff Temp Vind Temperature",
                Some("temperature"),
                "Vind",
            ),
            e(
                "sensor.sonoff_temp_vind_humidity",
                "Sonoff Temp Vind Humidity",
                Some("humidity"),
                "Vind",
            ),
            e(
                "sensor.hallen_temperature",
                "Hallen - temp/hmd sen Temperature",
                Some("temperature"),
                "hall",
            ),
            e(
                "switch.ventilation",
                "Ventilation",
                None,
                "Pannrum / maskinrum",
            ),
            e(
                "sensor.ventilation_power",
                "Ventilation Power",
                Some("power"),
                "Pannrum / maskinrum",
            ),
            e("light.lampa_soffa", "Lampa Soffa", None, "Vardagsrum"),
        ],
    }
}

#[test]
fn english_words_find_swedish_rooms_and_sensor_kinds() {
    let w = swedish_home();
    let cases = [
        (
            "when water in bathroom\n  notify \"Water!\"\n",
            "binary_sensor.fuktsensor_badrum",
        ),
        (
            "when leak in badrum\n  notify \"Water!\"\n",
            "binary_sensor.fuktsensor_badrum",
        ),
        (
            "when water in the bathroom for 1 min\n  notify \"Water!\"\n",
            "binary_sensor.fuktsensor_badrum",
        ),
        (
            "when attic temperature goes below 0\n  notify \"Frost\"\n",
            "sensor.sonoff_temp_vind_temperature",
        ),
        (
            "when temperature in hallway goes above 25\n  notify \"Warm\"\n",
            "sensor.hallen_temperature",
        ),
        (
            "when boiler room power goes above 400\n  notify \"Busy\"\n",
            "sensor.ventilation_power",
        ),
        ("at 22:00\n  boiler room switch off\n", "switch.ventilation"),
        ("at 22:00\n  living room lamp off\n", "light.lampa_soffa"),
    ];
    for (src, want) in cases {
        let st = translate(src, &w).unwrap_or_else(|e| panic!("{src}→ {e}"));
        assert!(st.contains(want), "{src}→ expected {want} in\n{st}");
    }
    // A kind the home doesn't have says so.
    let e = translate("when smoke in kitchen\n  notify \"Fire\"\n", &w).unwrap_err();
    assert!(e.message.contains("no smoke detector"), "{e}");
    // Water in the bathroom fires once, when it is detected.
    let unit = DslCompiler
        .compile(
            "when water in bathroom\n  notify \"Water!\"\n",
            &w,
            &Options::default(),
        )
        .unwrap()
        .unit;
    let mut eng = Engine::new();
    let set = |eng: &mut Engine, s: &str| {
        eng.set_entity(
            "binary_sensor.fuktsensor_badrum",
            Some(EntityValue {
                state: s.into(),
                ..Default::default()
            }),
        );
        eng.run(0, WallClock::default(), 0).len()
    };
    eng.load("t", unit, 0);
    assert_eq!(set(&mut eng, "off"), 0);
    assert_eq!(set(&mut eng, "on"), 1);
    assert_eq!(set(&mut eng, "on"), 0);
}

#[test]
fn a_broken_rule_is_left_out_and_the_others_run() {
    let w = world();
    let src = "\
when front door opens
  notify phone \"Door\"

# A device that doesn't exist.
when garage door opens
  notify phone \"Garage\"

# A line that can't be read: its rule goes, not the next one.
when front door closes
  hallway light flicker wildly

rule \"Lights out\"
at 23:00
  hallway light off

this is not a rule
  hallway light on
";
    let c = DslCompiler.compile(src, &w, &Options::default()).unwrap();
    let lines: Vec<u32> = c.skipped.iter().map(|e| e.line).collect();
    assert_eq!(lines, [5, 10, 16], "{:?}", c.skipped);
    assert!(c.skipped[0].message.contains("garage"), "{}", c.skipped[0]);
    assert_eq!(
        c.unit.instances.len(),
        2,
        "the door and lights-out rules run"
    );
    let st = c.structured_text.unwrap();
    assert!(st.contains("Lights out") && !st.contains("Garage"), "{st}");

    // The strict form still fails on the first problem, and a file where nothing works fails.
    assert_eq!(translate(src, &w).unwrap_err().line, 5);
    let e = DslCompiler
        .compile(
            "when garage door opens\n  notify \"x\"\n",
            &w,
            &Options::default(),
        )
        .err()
        .unwrap();
    assert!(e.message.contains("garage"), "{e}");
}

#[test]
fn a_skipped_rule_does_not_claim_its_devices() {
    let w = world();
    // The first rule fails after naming the hallway light; the second may still control it.
    let src = "\
while hallway motion is on
  hallway light on
  garage light on

while front door is open
  hallway light on
";
    let c = DslCompiler.compile(src, &w, &Options::default()).unwrap();
    assert_eq!(c.skipped.len(), 1, "{:?}", c.skipped);
    assert_eq!(c.skipped[0].line, 3);
    assert_eq!(c.unit.instances.len(), 1);
}

#[test]
fn set_a_fan_level_by_its_option() {
    let mut w = world();
    // A plug called Ventilation and the unit's fan-level select, as in a real home.
    w.entities.push(WorldEntity {
        entity_id: "switch.ventilation".into(),
        name: Some("Ventilation".into()),
        state: "on".into(),
        ..Default::default()
    });
    w.entities.push(WorldEntity {
        entity_id: "select.ventilation_fan_level".into(),
        name: Some("Ventilation Fan level".into()),
        state: "Normal".into(),
        options: ["Off", "Low", "Normal", "High", "Boost mode"]
            .map(str::to_string)
            .to_vec(),
        ..Default::default()
    });
    let st = translate(
        "when living room humidity goes above 70\n  set ventilation to high\n",
        &w,
    )
    .unwrap();
    assert!(
        st.contains(
            "'select.select_option', 'select.ventilation_fan_level', '{\"option\":\"High\"}'"
        ),
        "the select, with its own spelling: {st}"
    );
    let st = translate(
        "when living room humidity goes below 60\n  set ventilation fan level to boost_mode\n",
        &w,
    )
    .unwrap();
    assert!(st.contains("\"option\":\"Boost mode\""), "{st}");
    let e = translate(
        "when living room humidity goes above 70\n  set ventilation to turbo\n",
        &w,
    )
    .unwrap_err();
    assert_eq!(
        e.message,
        "`turbo` isn't one of Ventilation Fan level's options: Off, Low, Normal, High, Boost mode"
    );
    // A number still means a level: the living room lamp's brightness.
    let st = translate("when front door opens\n  set living room lamp to 40%\n", &w).unwrap();
    assert!(st.contains("light.turn_on"), "{st}");
}
