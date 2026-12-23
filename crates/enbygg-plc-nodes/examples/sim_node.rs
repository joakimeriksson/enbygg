//! A simulated PLC node: the real node logic over MQTT, with a tank instead of pins.
//!
//! ```text
//! cargo run -p enbygg-plc-nodes --example sim_node -- --host 127.0.0.1 --port 1883 \
//!     --id sim-tank --key "$(enbygg plc-key sim-tank)"
//! ```
//!
//! Its pins: `%IW0` tank level (0–100 %), `%IX0.0` a button, `%QX0.0` the pump, `%QX0.1` a lamp.
//! The tank drains by 1 % a second and the pump fills it by 3 % a second.
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use enbygg_plc_node::protocol::from_hex;
use enbygg_plc_node::{IoPoint, NodeConfig, Stored};
use enbygg_plc_nodes::BrokerConfig;
use enbygg_plc_nodes::drive::{self, Effect};
use tokio::sync::mpsc;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (mut host, mut port, mut id, mut key) = (
        "127.0.0.1".to_string(),
        1883u16,
        "sim-tank".to_string(),
        None,
    );
    while let Some(a) = args.next() {
        let v = args.next().unwrap_or_default();
        match a.as_str() {
            "--host" => host = v,
            "--port" => port = v.parse().unwrap(),
            "--id" => id = v,
            "--key" => key = Some(from_hex(&v).expect("--key is hex, from `enbygg plc-key ID`")),
            _ => panic!("unknown option {a}"),
        }
    }
    if key.is_none() {
        eprintln!("no --key: the node accepts unsigned programs (fine for a test, not for a home)");
    }
    let config = NodeConfig {
        id: id.clone(),
        name: "Simulated tank".into(),
        board: "simulator".into(),
        firmware: env!("CARGO_PKG_VERSION").into(),
        io: vec![
            IoPoint::new("%IW0", "tank level", "simulated"),
            IoPoint::new("%IX0.0", "button", "simulated"),
            IoPoint::new("%QX0.0", "pump", "simulated"),
            IoPoint::new("%QX0.1", "lamp", "simulated"),
        ],
        key,
        bus: None,
    };
    let (fx_tx, mut fx) = mpsc::unbounded_channel();
    let broker = BrokerConfig {
        host,
        port,
        username: None,
        password: None,
        client_id: id,
    };
    let mut level = 50.0f64;
    let pins = drive::spawn(
        broker,
        config,
        Stored::default(),
        vec![("%IW0".into(), level), ("%IX0.0".into(), 0.0)],
        fx_tx,
    );
    let mut pump = false;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            e = fx.recv() => match e {
                Some(Effect::SetPin(a, v)) => {
                    if a == "%QX0.0" { pump = v != 0.0; }
                    println!("{a} = {v}");
                }
                Some(Effect::Save(k, _)) => println!("saved {k}"),
                Some(Effect::Log(warn, t)) => println!("{}{t}", if warn { "warning: " } else { "" }),
                None => return,
            },
            _ = tick.tick() => {
                level = (level - 1.0 + if pump { 3.0 } else { 0.0 }).clamp(0.0, 100.0);
                let _ = pins.send(("%IW0".into(), level.round()));
            }
        }
    }
}
