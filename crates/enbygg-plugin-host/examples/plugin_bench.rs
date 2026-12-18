//! What a sandboxed plugin costs per event: the P1 plugin parsing a full meter telegram,
//! natively and in wasmi. Build the `.wasm` first with `scripts/build-plugins.sh`.
//!
//! cargo run --release -p enbygg-plugin-host --example plugin_bench

#![allow(clippy::unwrap_used)]

use std::time::Instant;

use enbygg_plugin::{Envelope, Event};
use enbygg_plugin_host::{Factory, Instance, native};
use serde_json::json;

fn telegram() -> Vec<u8> {
    let mut body = String::from("/ELL5\\253833635_A\r\n\r\n");
    for l in [
        "0-0:1.0.0(231218120000W)",
        "1-0:1.8.0(00006678.394*kWh)",
        "1-0:2.8.0(00000012.500*kWh)",
        "1-0:3.8.0(00000020.000*kvarh)",
        "1-0:4.8.0(00000300.000*kvarh)",
        "1-0:1.7.0(0001.234*kW)",
        "1-0:2.7.0(0000.000*kW)",
        "1-0:3.7.0(0000.100*kvar)",
        "1-0:4.7.0(0000.000*kvar)",
        "1-0:21.7.0(0000.400*kW)",
        "1-0:41.7.0(0000.500*kW)",
        "1-0:61.7.0(0000.300*kW)",
        "1-0:22.7.0(0000.000*kW)",
        "1-0:42.7.0(0000.000*kW)",
        "1-0:62.7.0(0000.000*kW)",
        "1-0:32.7.0(230.1*V)",
        "1-0:52.7.0(231.4*V)",
        "1-0:72.7.0(229.8*V)",
        "1-0:31.7.0(001.8*A)",
        "1-0:51.7.0(002.2*A)",
        "1-0:71.7.0(001.3*A)",
    ] {
        body.push_str(l);
        body.push_str("\r\n");
    }
    body.push('!');
    format!(
        "{body}{:04X}\r\n",
        enbygg_plugin_p1::dsmr::crc16(body.as_bytes())
    )
    .into_bytes()
}

fn bench(name: &str, mut inst: Box<dyn Instance>) {
    let ev = |event| Envelope { now_ms: 0, event };
    inst.handle(ev(Event::Start {
        config: json!({"host": "x"}),
        stored: None,
    }))
    .unwrap();
    inst.handle(ev(Event::Connected {
        conn: 1,
        certificate: None,
    }))
    .unwrap();
    let t = telegram();
    let mut actions = 0;
    for _ in 0..50 {
        actions = inst
            .handle(ev(Event::Received {
                conn: 1,
                data: t.clone(),
            }))
            .unwrap()
            .len();
    }
    let n = 2_000;
    let start = Instant::now();
    for _ in 0..n {
        inst.handle(ev(Event::Received {
            conn: 1,
            data: t.clone(),
        }))
        .unwrap();
    }
    let per = start.elapsed() / n;
    println!(
        "{name:<8} {per:>10.1?} per telegram ({} bytes in, {actions} state updates out)",
        t.len()
    );
}

fn main() {
    bench("native", native::<enbygg_plugin_p1::P1>().create().unwrap());
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/wasm32-unknown-unknown/wasm/enbygg_plugin_p1.wasm"
    );
    match std::fs::read(path) {
        Ok(bytes) => {
            let t = Instant::now();
            let w = enbygg_plugin_host::Wasm::load(&bytes).unwrap();
            let load = t.elapsed();
            let t = Instant::now();
            let inst = w.create().unwrap();
            println!(
                "wasm: load+compile {load:.1?}, new instance {:.1?}",
                t.elapsed()
            );
            bench("wasm", inst);
        }
        Err(_) => println!("wasm: not built (scripts/build-plugins.sh)"),
    }
}
