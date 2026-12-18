//! Rough engine benchmark: `cargo run --release -p enbygg-rules --example bench`.
//!
//! Loads N copies of a typical rule (motion + sun → light, with a 5 min off-delay), then
//! measures one entity change → one run, which re-scans only the programs reading it.

use std::time::Instant;

use enbygg_rules::{Engine, EntityValue, Options, WallClock, compile_st};

fn rule(i: usize) -> String {
    format!(
        "{{task 'on_change'}}
PROGRAM r{i}
VAR
  motion : BOOL; {{entity 'binary_sensor.motion_{i}'}}
  sun : BOOL; {{entity 'sun.sun' is 'above_horizon'}}
  light : BOOL; {{entity 'light.l_{i}'}}
  keep : TOF;
END_VAR
keep(IN := motion AND NOT sun, PT := T#5m);
light := keep.Q;
END_PROGRAM
"
    )
}

fn main() {
    for n in [1usize, 100, 10_000] {
        let src: String = (0..n).map(rule).collect();
        let t = Instant::now();
        let unit = compile_st(&src, &Options::default()).expect("compiles");
        let compile = t.elapsed();
        let mut e = Engine::new();
        let v = |s: &str| {
            Some(EntityValue {
                state: s.into(),
                ..Default::default()
            })
        };
        e.set_entity("sun.sun", v("below_horizon"));
        e.load("bench", unit, 0);
        e.run(0, WallClock::default(), 0);
        let iters: usize = std::env::var("BENCH_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200_000);
        // Built up front: the loop measures the engine, not the benchmark's own formatting.
        let ids: Vec<String> = (0..n)
            .map(|i| format!("binary_sensor.motion_{i}"))
            .collect();
        let (on, off) = (v("on"), v("off"));
        let t = Instant::now();
        let mut cmds = 0;
        for k in 0..iters {
            let value = if (k / n) % 2 == 0 {
                on.clone()
            } else {
                off.clone()
            };
            e.set_entity(&ids[k % n], value);
            cmds += e.run(k as i64, WallClock::default(), 0).len();
        }
        let per = t.elapsed().as_nanos() as f64 / iters as f64;
        println!(
            "{n:>6} rules: compile {:>7.1} ms, state change → scan → output {per:>6.0} ns ({cmds} commands)",
            compile.as_secs_f64() * 1e3
        );
    }
}
