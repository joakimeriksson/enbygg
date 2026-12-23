//! MQTT on its own thread, so a slow or missing broker never holds up a scan. Uses enbygg's
//! own MQTT codec over a plain TCP socket.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use enbygg_mqtt::{Connect, ConnectCode, Decoder, Packet, Publish, QoS, Will};

pub struct Target {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub client_id: String,
    pub will: (String, Vec<u8>),
}

/// From the network to the node.
pub enum Up {
    Connected,
    Message { topic: String, payload: Vec<u8> },
    Lost,
}

/// From the node to the network.
pub enum Down {
    Publish {
        topic: String,
        payload: Vec<u8>,
        retain: bool,
    },
    Subscribe(String),
    Unsubscribe(String),
}

const BACKOFF_S: [u64; 5] = [1, 2, 5, 10, 30];

/// Start the MQTT thread. It waits for `online` (Wi-Fi up) before connecting.
pub fn spawn(
    target: Target,
    online: Arc<AtomicBool>,
    up: Sender<Up>,
) -> std::io::Result<Sender<Down>> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("mqtt".into())
        .stack_size(12 * 1024)
        .spawn(move || run(target, online, up, rx))?;
    Ok(tx)
}

fn run(target: Target, online: Arc<AtomicBool>, up: Sender<Up>, rx: Receiver<Down>) {
    let mut failures = 0usize;
    loop {
        while !online.load(Ordering::Relaxed) {
            drain(&rx);
            std::thread::sleep(Duration::from_millis(200));
        }
        match session(&target, &up, &rx, &online) {
            Ok(()) => failures = 0,
            Err(e) => {
                log::warn!("mqtt {}:{}: {e}", target.host, target.port);
                failures += 1;
            }
        }
        if up.send(Up::Lost).is_err() {
            return;
        }
        let wait = BACKOFF_S[failures.min(BACKOFF_S.len() - 1)];
        std::thread::sleep(Duration::from_secs(wait));
    }
}

/// While disconnected, what the node sends is dropped: it says it all again on connect.
fn drain(rx: &Receiver<Down>) {
    while rx.try_recv().is_ok() {}
}

fn session(
    target: &Target,
    up: &Sender<Up>,
    rx: &Receiver<Down>,
    online: &AtomicBool,
) -> Result<(), String> {
    let addr = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot find the broker: {e}"))?
        .next()
        .ok_or("cannot find the broker")?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .map_err(|e| e.to_string())?;
    let mut connect = Connect::new(&target.client_id);
    connect.keep_alive = 60;
    connect.username = target.username.clone();
    connect.password = target.password.clone().map(String::into_bytes);
    connect.will = Some(Will {
        topic: target.will.0.clone(),
        payload: target.will.1.clone(),
        qos: QoS::AtLeastOnce,
        retain: true,
    });
    stream
        .write_all(&Packet::Connect(connect).to_bytes())
        .map_err(|e| e.to_string())?;
    let mut decoder = Decoder::new(128 * 1024);
    let mut buf = [0u8; 2048];
    let mut connected = false;
    let mut packet_id = 0u16;
    let mut last_sent = Instant::now();
    let started = Instant::now();
    loop {
        if !online.load(Ordering::Relaxed) {
            return Err("Wi-Fi lost".into());
        }
        if !connected && started.elapsed() > Duration::from_secs(10) {
            return Err("no answer to CONNECT".into());
        }
        match stream.read(&mut buf) {
            Ok(0) => return Err("the broker closed the connection".into()),
            Ok(n) => {
                decoder.push(&buf[..n]);
                while let Some(p) = decoder.next_packet().map_err(|e| e.to_string())? {
                    match p {
                        Packet::ConnAck { code, .. } => {
                            if code != ConnectCode::Accepted {
                                return Err(format!("refused: {}", code.describe()));
                            }
                            connected = true;
                            log::info!("mqtt: connected to {}:{}", target.host, target.port);
                            up.send(Up::Connected).map_err(|_| "stopped")?;
                        }
                        Packet::Publish(p) => {
                            if let (QoS::AtLeastOnce, Some(id)) = (p.qos, p.packet_id) {
                                stream
                                    .write_all(&Packet::PubAck(id).to_bytes())
                                    .map_err(|e| e.to_string())?;
                            }
                            up.send(Up::Message {
                                topic: p.topic,
                                payload: p.payload,
                            })
                            .map_err(|_| "stopped")?;
                        }
                        _ => {}
                    }
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.to_string()),
        }
        while let Ok(d) = rx.try_recv() {
            if !connected {
                continue;
            }
            let packet = match d {
                Down::Publish {
                    topic,
                    payload,
                    retain,
                } => Packet::Publish(Publish::new(&topic, payload).retain(retain)),
                Down::Subscribe(filter) => {
                    packet_id = packet_id.wrapping_add(1).max(1);
                    Packet::Subscribe {
                        packet_id,
                        filters: vec![(filter, QoS::AtMostOnce)],
                    }
                }
                Down::Unsubscribe(filter) => {
                    packet_id = packet_id.wrapping_add(1).max(1);
                    Packet::Unsubscribe {
                        packet_id,
                        filters: vec![filter],
                    }
                }
            };
            stream
                .write_all(&packet.to_bytes())
                .map_err(|e| e.to_string())?;
            last_sent = Instant::now();
        }
        if connected && last_sent.elapsed() > Duration::from_secs(30) {
            stream
                .write_all(&Packet::PingReq.to_bytes())
                .map_err(|e| e.to_string())?;
            last_sent = Instant::now();
        }
    }
}
