//! A small MQTT 3.1.1 broker, built into enbygg.
//!
//! Zigbee2MQTT, Tasmota, ESPHome, Shelly and Valetudo all talk MQTT. With this broker they
//! connect straight to enbygg, so a home needs no separate Mosquitto to install, configure
//! and keep running. It is deliberately small:
//!
//! - **QoS 0 and 1 out, 0–2 in.** QoS 2 publishes are accepted (and de-duplicated); delivery
//!   to subscribers is at most QoS 1, which every home device library handles.
//! - **Retained messages, saved to disk.** Discovery configs survive a restart of enbygg.
//! - **Wills, keep-alive, client takeover** (a second connection with the same id replaces
//!   the first), wildcards and `$`-topics as the spec says.
//! - **Clean sessions only.** A client asking for a persistent session is accepted with
//!   `session present = false`, so it re-subscribes, which they all do.
//! - **Passwords or anonymous.** With any users configured, every client must log in.
//! - **Bounded.** A packet size limit, a connection limit, and a client that cannot keep up
//!   with its messages is disconnected rather than allowed to grow a queue.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use enbygg_mqtt::{Connect, ConnectCode, Decoder, Packet, Publish, QoS, SUBACK_FAILURE};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};

/// Messages queued for one client before it is considered too slow and disconnected.
const CLIENT_QUEUE: usize = 4096;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Username → password. Empty: anyone may connect (anonymous).
    pub users: BTreeMap<String, String>,
    /// Largest packet accepted, in bytes.
    pub max_packet: usize,
    pub max_clients: usize,
    /// Where retained messages are kept across restarts. `None`: in memory only.
    pub retained_file: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([0, 0, 0, 0], 1883)),
            users: BTreeMap::new(),
            // Zigbee2MQTT's bridge/devices can be several hundred kB in a big home.
            max_packet: 4 << 20,
            max_clients: 256,
            retained_file: None,
        }
    }
}

enum Out {
    Publish(Arc<Publish>, QoS),
    Kick(&'static str),
}

struct Client {
    conn: u64,
    tx: mpsc::Sender<Out>,
    subs: Vec<(String, QoS)>,
}

#[derive(Default)]
struct State {
    clients: HashMap<String, Client>,
    retained: BTreeMap<String, Arc<Publish>>,
}

struct Shared {
    config: Config,
    users: Mutex<BTreeMap<String, String>>,
    state: Mutex<State>,
    next_conn: AtomicU64,
    connections: AtomicUsize,
    retained_dirty: Notify,
    saved: Mutex<()>,
}

/// A running broker. Cloning gives another handle to the same broker.
#[derive(Clone)]
pub struct Broker {
    shared: Arc<Shared>,
    addr: SocketAddr,
}

impl Broker {
    /// Bind and start serving in the background.
    pub async fn start(config: Config) -> std::io::Result<Broker> {
        let listener = TcpListener::bind(config.listen).await?;
        let addr = listener.local_addr()?;
        let mut state = State::default();
        if let Some(path) = &config.retained_file {
            state.retained = load_retained(path);
            if !state.retained.is_empty() {
                tracing::debug!(
                    "mqtt broker: {} retained messages restored",
                    state.retained.len()
                );
            }
        }
        let shared = Arc::new(Shared {
            users: Mutex::new(config.users.clone()),
            config,
            state: Mutex::new(state),
            next_conn: AtomicU64::new(1),
            connections: AtomicUsize::new(0),
            retained_dirty: Notify::new(),
            saved: Mutex::new(()),
        });
        if shared.config.retained_file.is_some() {
            let s = shared.clone();
            tokio::spawn(async move {
                loop {
                    s.retained_dirty.notified().await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    s.save_retained();
                }
            });
        }
        let s = shared.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, peer)) => {
                        let s = s.clone();
                        tokio::spawn(async move { s.serve(stream, peer).await });
                    }
                    Err(e) => {
                        tracing::warn!("mqtt broker: accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
        Ok(Broker { shared, addr })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Add (or change) a login, e.g. for enbygg's own MQTT client.
    pub fn add_user(&self, name: &str, password: &str) {
        self.shared
            .users
            .lock()
            .insert(name.to_string(), password.to_string());
    }

    /// Whether clients must log in.
    pub fn requires_login(&self) -> bool {
        !self.shared.users.lock().is_empty()
    }

    pub fn client_count(&self) -> usize {
        self.shared.state.lock().clients.len()
    }

    pub fn retained_count(&self) -> usize {
        self.shared.state.lock().retained.len()
    }

    /// Write retained messages to disk now (also done 2 s after each change).
    pub fn flush(&self) {
        self.shared.save_retained();
    }

    /// Publish from inside enbygg, as if a client had.
    pub fn publish(&self, publish: Publish) {
        self.shared.route(publish);
    }
}

impl Shared {
    fn check_login(&self, c: &Connect) -> bool {
        let users = self.users.lock();
        if users.is_empty() {
            return true;
        }
        match (&c.username, &c.password) {
            (Some(u), Some(p)) => users
                .get(u)
                .is_some_and(|want| constant_eq(want.as_bytes(), p)),
            _ => false,
        }
    }

    async fn serve(self: Arc<Self>, stream: TcpStream, peer: SocketAddr) {
        let n = self.connections.fetch_add(1, Ordering::SeqCst);
        if n >= self.config.max_clients {
            self.connections.fetch_sub(1, Ordering::SeqCst);
            tracing::warn!("mqtt broker: refused {peer}: {n} connections already");
            return;
        }
        let _ = stream.set_nodelay(true);
        if let Err(e) = self.clone().session(stream, peer).await {
            tracing::debug!("mqtt broker: {peer}: {e}");
        }
        self.connections.fetch_sub(1, Ordering::SeqCst);
    }

    async fn session(self: Arc<Self>, stream: TcpStream, peer: SocketAddr) -> Result<(), String> {
        let (mut rd, mut wr) = stream.into_split();
        let mut decoder = Decoder::new(self.config.max_packet);
        let mut buf = vec![0u8; 8192];

        // CONNECT first.
        let first = tokio::time::timeout(CONNECT_TIMEOUT, async {
            loop {
                if let Some(p) = decoder.next_packet().map_err(|e| e.to_string())? {
                    return Ok::<_, String>(p);
                }
                let n = rd.read(&mut buf).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("closed before CONNECT".into());
                }
                decoder.push(&buf[..n]);
            }
        })
        .await
        .map_err(|_| "no CONNECT in time".to_string())??;
        let Packet::Connect(connect) = first else {
            return Err("first packet was not CONNECT".into());
        };
        let refuse = |code: ConnectCode| {
            Packet::ConnAck {
                session_present: false,
                code,
            }
            .to_bytes()
        };
        if connect.level == 0 {
            let _ = wr.write_all(&refuse(ConnectCode::BadProtocol)).await;
            return Err("unsupported protocol level".into());
        }
        if !self.check_login(&connect) {
            tracing::warn!(
                "mqtt broker: {peer} gave a wrong username or password ({})",
                connect.username.as_deref().unwrap_or("no username")
            );
            let _ = wr.write_all(&refuse(ConnectCode::BadCredentials)).await;
            return Err("bad login".into());
        }
        let conn = self.next_conn.fetch_add(1, Ordering::SeqCst);
        let client_id = if connect.client_id.is_empty() {
            if !connect.clean_session {
                let _ = wr.write_all(&refuse(ConnectCode::IdRejected)).await;
                return Err("empty client id with a persistent session".into());
            }
            format!("enbygg-auto-{conn}")
        } else {
            connect.client_id.clone()
        };

        let (tx, mut rx) = mpsc::channel(CLIENT_QUEUE);
        {
            let mut st = self.state.lock();
            if let Some(old) = st.clients.insert(
                client_id.clone(),
                Client {
                    conn,
                    tx,
                    subs: Vec::new(),
                },
            ) {
                let _ = old
                    .tx
                    .try_send(Out::Kick("another connection took over its client id"));
            }
        }
        tracing::debug!("mqtt broker: {client_id} connected from {peer}");
        wr.write_all(
            &Packet::ConnAck {
                session_present: false,
                code: ConnectCode::Accepted,
            }
            .to_bytes(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let keep_alive = match connect.keep_alive {
            0 => None,
            k => Some(Duration::from_millis(u64::from(k) * 1500)),
        };
        let mut next_id: u16 = 0;
        let mut qos2_in: Vec<u16> = Vec::new();
        let mut out = Vec::new();
        let result: Result<bool, String> = 'conn: loop {
            // Handle whatever whole packets are buffered.
            loop {
                let p = match decoder.next_packet() {
                    Ok(Some(p)) => p,
                    Ok(None) => break,
                    Err(e) => break 'conn Err(e.to_string()),
                };
                match p {
                    Packet::Publish(p) => {
                        if !enbygg_mqtt::valid_topic(&p.topic) {
                            break 'conn Err(format!(
                                "published to an invalid topic {:?}",
                                p.topic
                            ));
                        }
                        let fresh = match (p.qos, p.packet_id) {
                            (QoS::AtLeastOnce, Some(id)) => {
                                Packet::PubAck(id).encode(&mut out);
                                true
                            }
                            (QoS::ExactlyOnce, Some(id)) => {
                                Packet::PubRec(id).encode(&mut out);
                                if qos2_in.contains(&id) {
                                    false
                                } else {
                                    qos2_in.push(id);
                                    true
                                }
                            }
                            _ => true,
                        };
                        if fresh {
                            self.route(p);
                        }
                    }
                    Packet::PubRel(id) => {
                        qos2_in.retain(|x| *x != id);
                        Packet::PubComp(id).encode(&mut out);
                    }
                    Packet::Subscribe { packet_id, filters } => {
                        let mut codes = Vec::with_capacity(filters.len());
                        let mut retained = Vec::new();
                        {
                            let mut st = self.state.lock();
                            let State {
                                clients,
                                retained: kept,
                            } = &mut *st;
                            let Some(c) = clients.get_mut(&client_id).filter(|c| c.conn == conn)
                            else {
                                break 'conn Ok(false);
                            };
                            for (f, q) in filters {
                                if !enbygg_mqtt::valid_filter(&f) {
                                    codes.push(SUBACK_FAILURE);
                                    continue;
                                }
                                let q = q.min(QoS::AtLeastOnce);
                                codes.push(q as u8);
                                for (topic, msg) in kept.iter() {
                                    if enbygg_mqtt::matches(&f, topic) {
                                        retained.push((msg.clone(), q.min(msg.qos)));
                                    }
                                }
                                match c.subs.iter_mut().find(|(have, _)| *have == f) {
                                    Some(s) => s.1 = q,
                                    None => c.subs.push((f, q)),
                                }
                            }
                        }
                        Packet::SubAck { packet_id, codes }.encode(&mut out);
                        for (msg, q) in retained {
                            encode_out(&mut out, &msg, q, true, &mut next_id);
                        }
                    }
                    Packet::Unsubscribe { packet_id, filters } => {
                        if let Some(c) = self
                            .state
                            .lock()
                            .clients
                            .get_mut(&client_id)
                            .filter(|c| c.conn == conn)
                        {
                            c.subs.retain(|(f, _)| !filters.contains(f));
                        }
                        Packet::UnsubAck(packet_id).encode(&mut out);
                    }
                    Packet::PingReq => Packet::PingResp.encode(&mut out),
                    Packet::Disconnect => break 'conn Ok(true),
                    Packet::PubAck(_) | Packet::PubRec(_) | Packet::PubComp(_) => {}
                    Packet::Connect(_) => break 'conn Err("a second CONNECT".into()),
                    other => {
                        break 'conn Err(format!("unexpected packet from a client: {other:?}"));
                    }
                }
            }
            if !out.is_empty() {
                if let Err(e) = wr.write_all(&out).await {
                    break Err(e.to_string());
                }
                out.clear();
            }
            let read = async {
                match keep_alive {
                    Some(t) => tokio::time::timeout(t, rd.read(&mut buf))
                        .await
                        .unwrap_or_else(|_| {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "keep-alive expired",
                            ))
                        }),
                    None => rd.read(&mut buf).await,
                }
            };
            tokio::select! {
                n = read => match n {
                    Ok(0) => break Err("connection closed".into()),
                    Ok(n) => decoder.push(&buf[..n]),
                    Err(e) => break Err(e.to_string()),
                },
                msg = rx.recv() => match msg {
                    Some(Out::Publish(p, q)) => {
                        encode_out(&mut out, &p, q, false, &mut next_id);
                        // Batch whatever else is already queued.
                        while out.len() < 64 * 1024 {
                            match rx.try_recv() {
                                Ok(Out::Publish(p, q)) => encode_out(&mut out, &p, q, false, &mut next_id),
                                Ok(Out::Kick(why)) => break 'conn Err(why.into()),
                                Err(_) => break,
                            }
                        }
                    }
                    Some(Out::Kick(why)) => break Err(why.into()),
                    None => break Err("removed".into()),
                },
            }
        };

        // Gone: forget the client (unless a newer connection already took its id) and send
        // its will if it did not say goodbye.
        {
            let mut st = self.state.lock();
            if st.clients.get(&client_id).is_some_and(|c| c.conn == conn) {
                st.clients.remove(&client_id);
            }
        }
        let clean = matches!(result, Ok(true));
        if !clean && let Some(w) = connect.will {
            let mut p = Publish::new(&w.topic, w.payload).retain(w.retain);
            p.qos = w.qos;
            self.route(p);
        }
        match result {
            Ok(_) => {
                tracing::debug!("mqtt broker: {client_id} disconnected");
                Ok(())
            }
            Err(e) => Err(format!("{client_id}: {e}")),
        }
    }

    /// Deliver a publish to every matching subscriber, and keep it if retained.
    fn route(&self, mut p: Publish) {
        p.dup = false;
        p.packet_id = None;
        let retain = p.retain;
        p.retain = false;
        let msg = Arc::new(p);
        let mut slow = Vec::new();
        {
            let mut st = self.state.lock();
            if retain {
                if msg.payload.is_empty() {
                    st.retained.remove(&msg.topic);
                } else {
                    st.retained.insert(msg.topic.clone(), msg.clone());
                }
                self.retained_dirty.notify_one();
            }
            for (id, c) in &st.clients {
                let best = c
                    .subs
                    .iter()
                    .filter(|(f, _)| enbygg_mqtt::matches(f, &msg.topic))
                    .map(|(_, q)| *q)
                    .max();
                if let Some(q) = best
                    && c.tx
                        .try_send(Out::Publish(msg.clone(), q.min(msg.qos)))
                        .is_err()
                {
                    slow.push((id.clone(), c.tx.clone()));
                }
            }
        }
        for (id, tx) in slow {
            tracing::warn!(
                "mqtt broker: disconnecting {id}: it is not keeping up with its messages"
            );
            // The queue is full, so the kick may not fit either; dropping the client does it.
            let _ = tx.try_send(Out::Kick("too slow"));
            let mut st = self.state.lock();
            if st.clients.get(&id).is_some_and(|c| c.tx.same_channel(&tx)) {
                st.clients.remove(&id);
            }
        }
    }

    fn save_retained(&self) {
        let Some(path) = &self.config.retained_file else {
            return;
        };
        let _one_at_a_time = self.saved.lock();
        let mut data = Vec::new();
        for m in self.state.lock().retained.values() {
            let mut p = (**m).clone();
            p.retain = true;
            if p.qos != QoS::AtMostOnce {
                p.packet_id = Some(1);
            }
            Packet::Publish(p).encode(&mut data);
        }
        if let Err(e) = write_atomic(path, &data) {
            tracing::warn!(
                "mqtt broker: could not save retained messages to {}: {e}",
                path.display()
            );
        }
    }
}

fn encode_out(out: &mut Vec<u8>, p: &Publish, qos: QoS, retain: bool, next_id: &mut u16) {
    let packet_id = if qos == QoS::AtMostOnce {
        None
    } else {
        *next_id = next_id.wrapping_add(1).max(1);
        Some(*next_id)
    };
    let p = Publish {
        topic: p.topic.clone(),
        payload: p.payload.clone(),
        qos,
        retain,
        dup: false,
        packet_id,
    };
    Packet::Publish(p).encode(out);
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn load_retained(path: &std::path::Path) -> BTreeMap<String, Arc<Publish>> {
    let mut out = BTreeMap::new();
    let Ok(data) = std::fs::read(path) else {
        return out;
    };
    let mut d = Decoder::new(usize::MAX);
    d.push(&data);
    loop {
        match d.next_packet() {
            Ok(Some(Packet::Publish(mut p))) => {
                p.retain = false;
                p.packet_id = None;
                out.insert(p.topic.clone(), Arc::new(p));
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(
                    "mqtt broker: {} is damaged ({e}); kept what was readable",
                    path.display()
                );
                break;
            }
        }
    }
    out
}

fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}
