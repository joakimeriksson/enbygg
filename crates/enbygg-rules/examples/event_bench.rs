//! Scans and CPU time for one simulated day of home PLC programs, scanned on every cycle
//! versus event-driven (skipping the scans that would change nothing).
//!
//! ```text
//! cargo run --release -p enbygg-rules --example event_bench
//! ```
//!
//! The day: a 100 ms cyclic task, a hallway motion sensor that trips about 150 times, a front
//! door opened 30 times, a bathroom humidity sensor reporting every minute, and the wall clock
//! running through midnight, morning and evening. The calls the programs make are compared, so
//! the numbers come from runs that did exactly the same thing.

use std::time::Instant;

use enbygg_rules::code::EventMode;
use enbygg_rules::{Command, Engine, EntityValue, Options, WallClock, compile_st};

const S: i64 = 1_000_000;
const DAY: i64 = 86_400 * S;

const PROGRAMS: &str = r#"
PROGRAM Hallway
VAR_INPUT
  motion : BOOL; {entity 'binary_sensor.hallway_motion'}
END_VAR
VAR_OUTPUT
  lamp : BOOL; {entity 'light.hallway'}
END_VAR
VAR
  night : BOOL;
  hold  : TOF;
END_VAR
night := NOW_TOD() >= TOD#19:00:00 OR NOW_TOD() < TOD#07:00:00;
hold(IN := motion AND night, PT := T#2m);
lamp := hold.Q;
END_PROGRAM

PROGRAM Door
VAR_INPUT
  door : BOOL; {entity 'binary_sensor.front_door'}
END_VAR
VAR_OUTPUT
  chime : BOOL; {entity 'switch.chime'}
  left_open : BOOL; {entity 'switch.door_warning'}
END_VAR
VAR
  opened : R_TRIG;
  ring   : TP;
  open5  : TON;
  count  : CTU;
END_VAR
opened(CLK := door);
ring(IN := opened.Q, PT := T#3s);
chime := ring.Q;
open5(IN := door, PT := T#5m);
left_open := open5.Q;
count(CU := door, R := NOW_TOD() < TOD#00:00:01, PV := 1000);
END_PROGRAM

PROGRAM Bathroom
VAR_INPUT
  humidity : REAL; {entity 'sensor.bathroom_humidity'}
END_VAR
VAR_OUTPUT
  fan : BOOL; {entity 'switch.bathroom_fan'}
END_VAR
VAR
  wet  : BOOL;
  hold : TOF;
END_VAR
IF humidity > 70.0 THEN
  wet := TRUE;
ELSIF humidity < 60.0 THEN
  wet := FALSE;
END_IF;
hold(IN := wet, PT := T#10m);
fan := hold.Q;
END_PROGRAM
"#;

struct Event {
    t: i64,
    entity: &'static str,
    state: String,
}

/// A day of input changes, from a fixed seed so every run sees the same day.
fn day() -> Vec<Event> {
    let mut seed = 7u64;
    let mut rnd = move |n: i64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as i64 % n
    };
    let mut ev = Vec::new();
    for _ in 0..150 {
        let t = rnd(DAY - 120 * S);
        ev.push(Event {
            t,
            entity: "binary_sensor.hallway_motion",
            state: "on".into(),
        });
        ev.push(Event {
            t: t + 20 * S + rnd(60 * S),
            entity: "binary_sensor.hallway_motion",
            state: "off".into(),
        });
    }
    for _ in 0..30 {
        let t = rnd(DAY - 900 * S);
        ev.push(Event {
            t,
            entity: "binary_sensor.front_door",
            state: "on".into(),
        });
        ev.push(Event {
            t: t + 5 * S + rnd(400 * S),
            entity: "binary_sensor.front_door",
            state: "off".into(),
        });
    }
    let mut h = 50.0;
    for m in 0..1440 {
        // Two showers a day; otherwise drifting around 50 %.
        let shower = (420..440).contains(&m) || (1290..1305).contains(&m);
        h = if shower {
            (h + 8.0f64).min(95.0)
        } else {
            h + (50.0 - h) * 0.05 + (rnd(11) - 5) as f64 * 0.1
        };
        ev.push(Event {
            t: m * 60 * S + 30 * S,
            entity: "sensor.bathroom_humidity",
            state: format!("{h:.1}"),
        });
    }
    ev.sort_by_key(|e| e.t);
    ev
}

struct Outcome {
    scans: u64,
    runs: u64,
    calls: Vec<(i64, String)>,
    cpu: std::time::Duration,
}

fn simulate(mode: EventMode, events: &[Event]) -> Outcome {
    let opts = Options {
        events: mode,
        ..Options::default()
    };
    let mut e = Engine::new();
    e.load("home", compile_st(PROGRAMS, &opts).expect("compiles"), 0);
    let clock = |t: i64| WallClock {
        tod: t.rem_euclid(DAY),
        weekday: 2,
    };
    let (mut calls, mut runs, mut next, mut now) = (Vec::new(), 0u64, 0usize, 0i64);
    let started = Instant::now();
    loop {
        if e.has_pending() || e.next_deadline().is_some_and(|d| d <= now) {
            runs += 1;
            for Command { request: r, .. } in e.run(now, clock(now), now) {
                calls.push((
                    now,
                    format!(
                        "{}.{} {}",
                        r.domain,
                        r.service,
                        r.entity_id.unwrap_or_default()
                    ),
                ));
            }
            continue;
        }
        let t = match (e.next_deadline(), events.get(next).map(|e| e.t)) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => match a.or(b) {
                Some(t) => t,
                None => break,
            },
        };
        if t >= DAY {
            break;
        }
        now = t;
        while next < events.len() && events[next].t <= now {
            let ev = &events[next];
            e.set_entity(
                ev.entity,
                Some(EntityValue {
                    state: ev.state.clone(),
                    ..Default::default()
                }),
            );
            next += 1;
        }
    }
    let cpu = started.elapsed();
    let scans = e.instances().iter().map(|i| i.scans).sum();
    Outcome {
        scans,
        runs,
        calls,
        cpu,
    }
}

fn main() {
    let events = day();
    println!(
        "One day, 3 programs on a 100 ms task, {} input changes.\n",
        events.len()
    );
    let cyclic = simulate(EventMode::Off, &events);
    let exact = simulate(EventMode::Exact, &events);
    let fast = simulate(EventMode::Fast, &events);
    assert_eq!(
        exact.calls, cyclic.calls,
        "exact mode must make the same calls at the same times"
    );
    println!(
        "{:<34} {:>12} {:>12} {:>12} {:>8}",
        "", "scans", "wake-ups", "CPU", "calls"
    );
    for (name, o) in [
        ("every cycle (IEC cyclic task)", &cyclic),
        ("event-driven, exact", &exact),
        ("event-driven, fast", &fast),
    ] {
        println!(
            "{name:<34} {:>12} {:>12} {:>9.1} ms {:>8}",
            o.scans,
            o.runs,
            o.cpu.as_secs_f64() * 1e3,
            o.calls.len()
        );
    }
    println!(
        "\nExact mode made the same {} calls at the same microseconds with {:.2} % fewer scans.",
        exact.calls.len(),
        100.0 * (1.0 - exact.scans as f64 / cyclic.scans as f64)
    );
    if fast.calls.len() != cyclic.calls.len() {
        println!(
            "Fast mode made {} calls: it also saw input changes shorter than the 100 ms cycle\n\
             (here the door closing and reopening within a few ms), which a cyclic task misses.",
            fast.calls.len()
        );
    }
}
