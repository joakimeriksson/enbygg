//! A small MQTT 3.1.1 client on tokio, over the I/O-free `enbygg-mqtt` codec: connects,
//! subscribes, delivers messages, reconnects with backoff.

use std::time::Duration;

use enbygg_mqtt::{Connect, Decoder, Packet, Publish, QoS};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

#[derive(Clone, Debug)]
pub struct BrokerConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub client_id: String,
}

pub enum Incoming {
    Connected,
    Disconnected,
    Message(Publish),
}

const MAX_PACKET: usize = 256 * 1024;
const BACKOFF: [u64; 6] = [1, 2, 5, 10, 30, 60];

/// Run forever: deliver what arrives on `filters` to `tx`, publish what comes on `rx`.
pub async fn run(
    config: BrokerConfig,
    filters: Vec<String>,
    tx: mpsc::UnboundedSender<Incoming>,
    mut rx: mpsc::UnboundedReceiver<Publish>,
) {
    let mut failures = 0usize;
    let mut warned = false;
    loop {
        match session(&config, &filters, &tx, &mut rx).await {
            Ok(()) => return, // every sender is gone: enbygg is shutting down
            Err(e) => {
                let _ = tx.send(Incoming::Disconnected);
                if !warned {
                    tracing::warn!(
                        "plc nodes: MQTT broker {}:{}: {e}; trying again",
                        config.host,
                        config.port
                    );
                    warned = true;
                }
                if e == "connected" {
                    failures = 0;
                }
                let wait = BACKOFF[failures.min(BACKOFF.len() - 1)];
                failures += 1;
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
        }
    }
}

async fn session(
    config: &BrokerConfig,
    filters: &[String],
    tx: &mpsc::UnboundedSender<Incoming>,
    rx: &mut mpsc::UnboundedReceiver<Publish>,
) -> Result<(), String> {
    let addr = format!("{}:{}", config.host, config.port);
    let mut stream = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&addr))
        .await
        .map_err(|_| "no answer".to_string())?
        .map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    let mut connect = Connect::new(&config.client_id);
    connect.keep_alive = 60;
    connect.username = config.username.clone();
    connect.password = config.password.clone().map(String::into_bytes);
    stream
        .write_all(&Packet::Connect(connect).to_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let mut decoder = Decoder::new(MAX_PACKET);
    let mut buf = vec![0u8; 16 * 1024];
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.tick().await;
    let mut connected = false;
    let mut packet_id = 0u16;
    loop {
        tokio::select! {
            n = stream.read(&mut buf) => {
                let n = n.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err(if connected { "connected".into() } else { "closed the connection".into() });
                }
                decoder.push(&buf[..n]);
                while let Some(packet) = decoder.next_packet().map_err(|e| e.to_string())? {
                    match packet {
                        Packet::ConnAck { code, .. } => {
                            if code != enbygg_mqtt::ConnectCode::Accepted {
                                return Err(format!("refused the connection: {}", code.describe()));
                            }
                            connected = true;
                            packet_id = packet_id.wrapping_add(1).max(1);
                            let sub = Packet::Subscribe {
                                packet_id,
                                filters: filters.iter().map(|f| (f.clone(), QoS::AtMostOnce)).collect(),
                            };
                            stream.write_all(&sub.to_bytes()).await.map_err(|e| e.to_string())?;
                            tracing::info!("plc nodes: connected to the MQTT broker {}", addr);
                            let _ = tx.send(Incoming::Connected);
                        }
                        Packet::Publish(p) => {
                            if let (QoS::AtLeastOnce, Some(id)) = (p.qos, p.packet_id) {
                                stream.write_all(&Packet::PubAck(id).to_bytes()).await.map_err(|e| e.to_string())?;
                            }
                            let _ = tx.send(Incoming::Message(p));
                        }
                        _ => {}
                    }
                }
            }
            out = rx.recv() => {
                let Some(p) = out else { return Ok(()) };
                if connected {
                    stream.write_all(&Packet::Publish(p).to_bytes()).await.map_err(|e| e.to_string())?;
                }
            }
            _ = ping.tick() => {
                stream.write_all(&Packet::PingReq.to_bytes()).await.map_err(|e| e.to_string())?;
            }
        }
    }
}
