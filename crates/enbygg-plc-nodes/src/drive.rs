//! Run a PLC node's logic over real MQTT on an ordinary computer: for the simulated node
//! (`examples/sim_node.rs`) and the tests. A real node does the same in its firmware, with real
//! pins and flash.

use std::time::Duration;

use enbygg_mqtt::Publish;
use enbygg_plc_node::{Clock, Input, Node, NodeConfig, Output, Stored, protocol};
use enbygg_rules::WallClock;
use tokio::sync::mpsc;

use crate::client::{self, BrokerConfig, Incoming};

/// What the node asks of its pins and flash.
pub enum Effect {
    SetPin(String, f64),
    Save(&'static str, serde_json::Value),
    Log(bool, String),
}

/// A simulated RS-485 bus: the answer to a frame, empty for silence.
pub type SimBus = Box<dyn FnMut(&[u8]) -> Vec<u8> + Send>;

/// Start `config` on `broker`. Pin readings go in on the returned sender; what the node does to
/// its pins, flash and log comes out on `effects`. The first readings are `inputs`.
pub fn spawn(
    broker: BrokerConfig,
    config: NodeConfig,
    stored: Stored,
    inputs: Vec<(String, f64)>,
    effects: mpsc::UnboundedSender<Effect>,
) -> mpsc::UnboundedSender<(String, f64)> {
    spawn_with_bus(broker, config, stored, inputs, effects, None)
}

/// [`spawn`], with devices on the node's RS-485 bus answered by `bus`. Without one, nothing
/// answers.
pub fn spawn_with_bus(
    broker: BrokerConfig,
    config: NodeConfig,
    stored: Stored,
    inputs: Vec<(String, f64)>,
    effects: mpsc::UnboundedSender<Effect>,
    mut bus: Option<SimBus>,
) -> mpsc::UnboundedSender<(String, f64)> {
    let (pin_tx, mut pin_rx) = mpsc::unbounded_channel::<(String, f64)>();
    let (in_tx, mut in_rx) = mpsc::unbounded_channel();
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let id = config.id.clone();
    let filters = vec![
        protocol::topic(&id, "program"),
        protocol::topic(&id, "cmd"),
        protocol::topic(&id, "bus"),
        format!("{}/#", protocol::STATE_PREFIX),
    ];
    let started = tokio::time::Instant::now();
    let clock = move || Clock {
        mono_us: started.elapsed().as_micros() as i64,
        wall: WallClock {
            tod: 12 * 3_600_000_000,
            weekday: 3,
        },
    };
    let first: Vec<(&str, f64)> = inputs.iter().map(|(a, v)| (a.as_str(), *v)).collect();
    let (mut node, out) = Node::new(config, stored, &first, clock());
    tokio::spawn(client::run(broker, filters, in_tx, out_rx));
    tokio::spawn(async move {
        // Carries out what the node asked for; returns the bus's answers to hand back.
        let mut carry = |out: Vec<Output>| -> Vec<Vec<u8>> {
            let mut replies = Vec::new();
            for o in out {
                match o {
                    Output::Publish {
                        topic,
                        payload,
                        retain,
                    } => {
                        let _ = out_tx.send(Publish::new(&topic, payload).retain(retain));
                    }
                    Output::SetPin { addr, value } => {
                        let _ = effects.send(Effect::SetPin(addr, value));
                    }
                    Output::Save { key, data } => {
                        let _ = effects.send(Effect::Save(key, data));
                    }
                    Output::Log { warn, text } => {
                        let _ = effects.send(Effect::Log(warn, text));
                    }
                    Output::Subscribe(_) | Output::Unsubscribe(_) | Output::BusOpen { .. } => {}
                    Output::BusSend { frame, .. } => {
                        replies.push(bus.as_mut().map(|b| b(&frame)).unwrap_or_default());
                    }
                }
            }
            replies
        };
        let mut replies = carry(out);
        loop {
            while let Some(frame) = replies.pop() {
                let more = carry(node.handle(Input::BusReply { frame }, clock()));
                replies.extend(more);
            }
            let wait = (node.next_deadline() - clock().mono_us).clamp(0, 60_000_000) as u64;
            let input = tokio::select! {
                m = in_rx.recv() => match m {
                    Some(Incoming::Connected) => Input::Connected,
                    Some(Incoming::Message(p)) => Input::Message { topic: p.topic, payload: p.payload },
                    Some(Incoming::Disconnected) => continue,
                    None => return,
                },
                p = pin_rx.recv() => match p {
                    Some((addr, value)) => Input::Pin { addr, value },
                    None => return,
                },
                _ = tokio::time::sleep(Duration::from_micros(wait)) => Input::Tick,
            };
            replies = carry(node.handle(input, clock()));
        }
    });
    pin_tx
}
