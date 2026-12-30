//! Runs one plugin instance: delivers events, carries out its actions, supervises it.
//!
//! Each instance is one task. Network I/O and timers run in their own tasks and feed events
//! back through a bounded channel, so a chatty device slows itself down rather than the house.
//! Events carry the instance's *generation*: after a crash and restart, late events from the
//! old generation's connections and timers are dropped.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use enbygg_core::domains::light::{self, Light, LightFeatures, LightHandle, LightState, TurnOn};
use enbygg_core::domains::notify::{self, Notify};
use enbygg_core::domains::select::{self, Select, SelectHandle};
use enbygg_core::domains::sensor::{
    self, BinarySensorHandle, SensorHandle, SensorSpec, SensorValue,
};
use enbygg_core::domains::switch::{self, Switch, SwitchHandle};
use enbygg_core::registry::EntityCategory;
use enbygg_core::{DeviceInfo, EntityHandle, EntityInfo, Hass, ServiceError, async_trait};
use enbygg_plugin::entity::{Command, EntityDesc, EntityState, Kind, StateClass};
use enbygg_plugin::{Action, Envelope, ErrorKind, Event, Json, Level, Manifest, Tls};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::runtime::{Factory, Instance};
use crate::{net, serial};

const QUEUE: usize = 256;
const RESTART_MIN: Duration = Duration::from_secs(5);
const RESTART_MAX: Duration = Duration::from_secs(600);
/// A plugin that ran this long without crashing starts the backoff ladder from the bottom.
const STABLE: Duration = Duration::from_secs(600);
/// How long a service call may wait for the plugin to restart before it is turned away. The
/// caller waits [`crate::services`]' 30 minutes in all, so a job the plugin limits to 25 still
/// ends before the caller gives up.
pub(crate) const CALL_WAIT: Duration = Duration::from_secs(60);
const WS_IDLE: Duration = Duration::from_secs(90);
const WS_PONG: Duration = Duration::from_secs(30);

pub(crate) enum Msg {
    Event {
        generation: u64,
        event: Event,
    },
    Command {
        entity: String,
        command: Command,
    },
    /// A call of one of the plugin's services, answered through `reply`.
    Call {
        service: String,
        data: Json,
        reply: oneshot::Sender<Result<Json, String>>,
        /// When it was called, so a call that waited out a restart isn't started late.
        sent: tokio::time::Instant,
    },
}

/// Changes to a running instance, on a channel of their own so they also reach an instance
/// waiting to restart after a crash.
pub(crate) enum Control {
    /// Restart now with this config (and plugin: a rebuilt `.wasm` file).
    Reconfigure {
        factory: Arc<dyn Factory>,
        config: Json,
    },
    /// Stop for good: the instance left the config.
    Stop,
}

enum Ent {
    Light(LightHandle),
    Switch(SwitchHandle),
    Binary(BinarySensorHandle),
    Sensor(SensorHandle),
    Select(SelectHandle),
    Notify(EntityHandle),
}

impl Ent {
    fn entity(&self) -> &EntityHandle {
        match self {
            Ent::Light(h) => h.entity(),
            Ent::Switch(h) => h.entity(),
            Ent::Binary(h) => h.entity(),
            Ent::Sensor(h) => h.entity(),
            Ent::Select(h) => h.entity(),
            Ent::Notify(h) => h,
        }
    }
}

enum Out {
    Bytes(Vec<u8>),
    Text(String),
}

struct Conn {
    out: mpsc::UnboundedSender<Out>,
    task: AbortHandle,
}

enum Outcome {
    Running,
    Crashed(String),
    Failed,
    Reconfigure {
        factory: Arc<dyn Factory>,
        config: Json,
    },
    Stopped,
}

pub(crate) struct Runner {
    hass: Hass,
    pub(crate) instance: String,
    manifest: Manifest,
    config: Json,
    storage: PathBuf,
    factory: Arc<dyn Factory>,
    tx: mpsc::Sender<Msg>,
    /// The queue the plugin's lights and switches send commands to. Shared, so entities made
    /// before a failed plugin started again reach the new queue.
    entity_tx: Arc<Mutex<mpsc::Sender<Msg>>>,
    generation: u64,
    allowed: Vec<(String, String)>,
    /// Serial ports the manifest allows, filled from the config.
    serial_ports: Vec<String>,
    entities: HashMap<String, Ent>,
    /// What each entity was added as, to see a changed name, room or kind after a restart.
    descs: HashMap<String, EntityDesc>,
    /// The entities this run of the plugin added (or added again).
    claimed: HashSet<String>,
    /// The last state the plugin published for each entity in this run, shown again when an
    /// entity is made again mid-run (the plugin sends a state only when it changes).
    last: HashMap<String, EntityState>,
    conns: HashMap<u32, Conn>,
    timers: HashMap<u32, AbortHandle>,
    requests: HashMap<u32, AbortHandle>,
    /// Service calls the plugin has not answered yet.
    calls: HashMap<u32, oneshot::Sender<Result<Json, String>>>,
    next_call: u32,
    warned: HashSet<String>,
    /// Whether anyone still holds the handle that changes or stops it.
    ctl_open: bool,
    /// Set while the plugin has refused its config and waits for a new one.
    pub(crate) failed: Arc<std::sync::atomic::AtomicBool>,
}

impl Runner {
    pub(crate) fn new(
        hass: Hass,
        instance: String,
        factory: Arc<dyn Factory>,
        config: Json,
        storage: PathBuf,
    ) -> (Self, mpsc::Receiver<Msg>) {
        let (tx, rx) = mpsc::channel(QUEUE);
        let manifest = factory.manifest().clone();
        let allowed = allowed(&manifest, &config);
        let serial_ports = manifest
            .serial
            .iter()
            .filter_map(|p| fill(p, &config))
            .collect();
        (
            Self {
                hass,
                instance,
                manifest,
                config,
                storage,
                factory,
                entity_tx: Arc::new(Mutex::new(tx.clone())),
                tx,
                generation: 0,
                allowed,
                serial_ports,
                entities: HashMap::new(),
                descs: HashMap::new(),
                claimed: HashSet::new(),
                last: HashMap::new(),
                conns: HashMap::new(),
                timers: HashMap::new(),
                requests: HashMap::new(),
                calls: HashMap::new(),
                next_call: 0,
                warned: HashSet::new(),
                ctl_open: true,
                failed: Arc::default(),
            },
            rx,
        )
    }

    pub(crate) async fn run(
        mut self,
        mut rx: mpsc::Receiver<Msg>,
        mut ctl: mpsc::UnboundedReceiver<Control>,
    ) {
        self.hass.mark_loaded(&self.manifest.id);
        self.offer();
        let mut backoff = RESTART_MIN;
        loop {
            self.reset_io();
            self.generation += 1;
            self.claimed.clear();
            self.last.clear();
            let started = Instant::now();
            let outcome = match self.factory.create() {
                Ok(mut inst) => self.serve(inst.as_mut(), &mut rx, &mut ctl).await,
                Err(e) => Outcome::Crashed(format!("could not start: {e}")),
            };
            self.reset_io();
            for e in self.entities.values() {
                e.entity().set_unavailable();
            }
            // What to start next: a new config, or nothing (stop for good).
            let next = match outcome {
                Outcome::Running | Outcome::Stopped => None,
                // Done for good unless the config changes: dropping the queue makes commands fail
                // with "not running", and the services say it stopped.
                Outcome::Failed => {
                    drop(std::mem::replace(&mut rx, mpsc::channel(1).1));
                    self.failed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    let next = match ctl.recv().await {
                        Some(Control::Reconfigure { factory, config }) => Some((factory, config)),
                        Some(Control::Stop) => None,
                        // Nobody can start it again: its services keep saying why it stopped.
                        None => return,
                    };
                    self.failed
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    if next.is_some() {
                        let (tx, new_rx) = mpsc::channel(QUEUE);
                        *self.entity_tx.lock() = tx.clone();
                        self.tx = tx;
                        rx = new_rx;
                    }
                    next
                }
                Outcome::Reconfigure { factory, config } => Some((factory, config)),
                Outcome::Crashed(why) => {
                    if started.elapsed() > STABLE {
                        backoff = RESTART_MIN;
                    }
                    tracing::error!(
                        "{}: plugin {why}; restarting in {} s",
                        self.instance,
                        backoff.as_secs()
                    );
                    let sleep = tokio::time::sleep(backoff);
                    backoff = (backoff * 2).min(RESTART_MAX);
                    tokio::pin!(sleep);
                    let control = loop {
                        tokio::select! {
                            _ = &mut sleep => break None,
                            c = ctl.recv(), if self.ctl_open => match c {
                                Some(c) => break Some(c),
                                // Nobody can change it any more: keep waiting.
                                None => self.ctl_open = false,
                            },
                        }
                    };
                    match control {
                        None => continue,
                        Some(Control::Reconfigure { factory, config }) => Some((factory, config)),
                        Some(Control::Stop) => None,
                    }
                }
            };
            match next {
                Some((factory, config)) => {
                    tracing::info!("{}: new config: restarting the plugin", self.instance);
                    let manifest = factory.manifest().clone();
                    if manifest != self.manifest {
                        // Another plugin, or a rebuilt one: its old services go, the new ones
                        // come with offer().
                        crate::services::withdraw(&self.hass, &self.manifest, &self.instance);
                        if manifest.id != self.manifest.id {
                            self.hass.mark_loaded(&manifest.id);
                        }
                    }
                    self.manifest = manifest;
                    self.allowed = allowed(&self.manifest, &config);
                    self.factory = factory;
                    self.config = config;
                    self.offer();
                    backoff = RESTART_MIN;
                }
                None => {
                    tracing::info!("{}: stopped", self.instance);
                    crate::services::withdraw(&self.hass, &self.manifest, &self.instance);
                    // Nothing provides its entities any more: they stay, unavailable, with
                    // the user's changes, and the user can delete them.
                    for (_, ent) in std::mem::take(&mut self.entities) {
                        let id = ent.entity().entity_id().to_string();
                        self.forget(&ent, &id);
                        self.hass.release_entity(&id);
                    }
                    return;
                }
            }
        }
    }

    fn offer(&self) {
        crate::services::offer(
            &self.hass,
            &self.manifest,
            &self.instance,
            &self.config,
            self.tx.clone(),
        );
    }

    async fn serve(
        &mut self,
        inst: &mut dyn Instance,
        rx: &mut mpsc::Receiver<Msg>,
        ctl: &mut mpsc::UnboundedReceiver<Control>,
    ) -> Outcome {
        let start = Event::Start {
            config: self.config.clone(),
            stored: self.load(),
        };
        match self.deliver(inst, start) {
            Outcome::Running => {}
            other => return other,
        }
        loop {
            let msg = tokio::select! {
                // Config changes come first, so a busy plugin can't hold one back.
                biased;
                c = ctl.recv(), if self.ctl_open => match c {
                    Some(Control::Reconfigure { factory, config }) => {
                        return Outcome::Reconfigure { factory, config };
                    }
                    Some(Control::Stop) => return Outcome::Stopped,
                    // The handle was dropped: nobody can change it any more, so it just runs.
                    None => {
                        self.ctl_open = false;
                        continue;
                    }
                },
                m = rx.recv() => match m {
                    Some(m) => m,
                    None => return Outcome::Running,
                },
            };
            let event = match msg {
                Msg::Event { generation, event } if generation == self.generation => event,
                Msg::Event { .. } => continue,
                Msg::Command { entity, command } => Event::Command { entity, command },
                Msg::Call {
                    service,
                    data,
                    reply,
                    sent,
                } => {
                    if sent.elapsed() > CALL_WAIT {
                        let _ = reply.send(Err(format!(
                            "the plugin was restarting when this was called, {} s ago: call again",
                            sent.elapsed().as_secs()
                        )));
                        continue;
                    }
                    self.next_call = self.next_call.wrapping_add(1);
                    let call = self.next_call;
                    self.calls.insert(call, reply);
                    Event::Call {
                        call,
                        service,
                        data,
                    }
                }
            };
            match &event {
                Event::Response { request, .. } => {
                    self.requests.remove(request);
                }
                Event::Closed { conn, .. } => {
                    self.conns.remove(conn);
                }
                Event::Timer { id } => {
                    self.timers.remove(id);
                }
                _ => {}
            }
            match self.deliver(inst, event) {
                Outcome::Running => {}
                other => return other,
            }
        }
    }

    fn deliver(&mut self, inst: &mut dyn Instance, event: Event) -> Outcome {
        let now_ms = now_ms();
        let actions = match inst.handle(Envelope { now_ms, event }) {
            Ok(a) => a,
            Err(e) => return Outcome::Crashed(e),
        };
        for a in actions {
            if let Outcome::Failed = self.apply(a) {
                return Outcome::Failed;
            }
        }
        Outcome::Running
    }

    fn reset_io(&mut self) {
        for (_, c) in self.conns.drain() {
            c.task.abort();
        }
        for (_, t) in self.timers.drain() {
            t.abort();
        }
        for (_, r) in self.requests.drain() {
            r.abort();
        }
        for (_, c) in self.calls.drain() {
            let _ = c.send(Err("the plugin restarted before answering".into()));
        }
    }

    fn event_sender(
        &self,
    ) -> impl Fn(Event) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync + 'static
    {
        let tx = self.tx.clone();
        let generation = self.generation;
        move |event| {
            let tx = tx.clone();
            Box::pin(async move {
                let _ = tx.send(Msg::Event { generation, event }).await;
            })
        }
    }

    fn permitted(&self, host: &str, port: u16) -> Result<(), enbygg_plugin::NetError> {
        let ok = self.allowed.iter().any(|(h, p)| {
            (h == "*" || h.eq_ignore_ascii_case(host)) && (p == "*" || *p == port.to_string())
        });
        if ok {
            Ok(())
        } else {
            tracing::warn!(
                "{}: blocked a connection to {host}:{port}, which the plugin's manifest does not allow",
                self.instance
            );
            Err(net::err(
                ErrorKind::NotPermitted,
                format!("{host}:{port} is not allowed by the plugin's manifest"),
            ))
        }
    }

    fn apply(&mut self, action: Action) -> Outcome {
        match action {
            Action::AddEntity { entity } => self.add_entity(entity),
            Action::Update { entity, state } => self.update(&entity, state),
            Action::Unavailable { entity: Some(key) } => {
                if let Some(e) = self.entities.get(&key) {
                    e.entity().set_unavailable();
                }
            }
            Action::RemoveEntity { entity } => self.remove_entity(&entity),
            Action::EntitiesDone => {
                let gone: Vec<String> = self
                    .entities
                    .keys()
                    .filter(|k| !self.claimed.contains(*k))
                    .cloned()
                    .collect();
                for key in gone {
                    self.remove_entity(&key);
                }
            }
            Action::Unavailable { entity: None } => {
                for e in self.entities.values() {
                    e.entity().set_unavailable();
                }
            }
            Action::Connect {
                conn,
                host,
                port,
                tls,
            } => self.connect(conn, host, port, tls),
            Action::Serial { conn, path, baud } => self.serial(conn, path, baud),
            Action::WebSocket {
                conn,
                url,
                headers,
                tls,
            } => self.websocket(conn, url, headers, tls),
            Action::Send { conn, data } => {
                if let Some(c) = self.conns.get(&conn) {
                    let _ = c.out.send(Out::Bytes(data));
                }
            }
            Action::WsSend { conn, text } => {
                if let Some(c) = self.conns.get(&conn) {
                    let _ = c.out.send(Out::Text(text));
                }
            }
            Action::Close { conn } => {
                if let Some(c) = self.conns.remove(&conn) {
                    c.task.abort();
                }
            }
            Action::Http { request, http } => {
                let send = self.event_sender();
                let check = net::target(&http.url).and_then(|t| self.permitted(&t.host, t.port));
                let task = tokio::spawn(async move {
                    let result = match check {
                        Ok(()) => net::http(http).await,
                        Err(e) => Err(e),
                    };
                    send(Event::Response { request, result }).await;
                });
                if let Some(old) = self.requests.insert(request, task.abort_handle()) {
                    old.abort();
                }
            }
            Action::Timer { id, after_ms } => {
                let send = self.event_sender();
                let task = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(after_ms)).await;
                    send(Event::Timer { id }).await;
                });
                if let Some(old) = self.timers.insert(id, task.abort_handle()) {
                    old.abort();
                }
            }
            Action::CancelTimer { id } => {
                if let Some(t) = self.timers.remove(&id) {
                    t.abort();
                }
            }
            Action::Store { data } => self.save(&data),
            Action::Reply { call, result } => {
                if let Some(c) = self.calls.remove(&call) {
                    let _ = c.send(result);
                }
            }
            Action::Log { level, message } => {
                let who = &self.instance;
                match level {
                    Level::Debug => tracing::debug!("{who}: {message}"),
                    Level::Info => tracing::info!("{who}: {message}"),
                    Level::Warn => tracing::warn!("{who}: {message}"),
                    Level::Error => tracing::error!("{who}: {message}"),
                }
            }
            Action::Notify { message } => {
                tracing::warn!("{}: {message}", self.instance);
                self.hass.bus().fire_json(
                    "enbygg_plugin_notice",
                    serde_json::json!({"plugin": self.instance, "message": message}),
                    enbygg_core::Context::new(None),
                );
            }
            Action::Fail { message } => {
                tracing::error!(
                    "{}: {message} (stopped; its saved data is {})",
                    self.instance,
                    self.storage.display()
                );
                self.hass.bus().fire_json(
                    "enbygg_plugin_notice",
                    serde_json::json!({"plugin": self.instance, "message": message, "stopped": true}),
                    enbygg_core::Context::new(None),
                );
                return Outcome::Failed;
            }
        }
        Outcome::Running
    }

    fn connect(&mut self, conn: u32, host: String, port: u16, tls: Option<Tls>) {
        if let Some(old) = self.conns.remove(&conn) {
            old.task.abort();
        }
        let send = self.event_sender();
        let check = self.permitted(&host, port);
        let (out_tx, out_rx) = mpsc::unbounded_channel::<Out>();
        let task = tokio::spawn(async move {
            if let Err(e) = check {
                send(Event::Closed {
                    conn,
                    error: Some(e),
                })
                .await;
                return;
            }
            let (stream, certificate) = match net::open(&host, port, tls.as_ref()).await {
                Ok(s) => s,
                Err(e) => {
                    send(Event::Closed {
                        conn,
                        error: Some(e),
                    })
                    .await;
                    return;
                }
            };
            send(Event::Connected { conn, certificate }).await;
            pump(conn, stream, out_rx, send).await;
        });
        self.conns.insert(
            conn,
            Conn {
                out: out_tx,
                task: task.abort_handle(),
            },
        );
    }

    fn serial(&mut self, conn: u32, path: String, baud: u32) {
        if let Some(old) = self.conns.remove(&conn) {
            old.task.abort();
        }
        let send = self.event_sender();
        let check = if self.serial_ports.contains(&path) {
            Ok(())
        } else {
            tracing::warn!(
                "{}: blocked opening the serial port {path}, which the plugin's manifest does not allow",
                self.instance
            );
            Err(net::err(
                ErrorKind::NotPermitted,
                format!("the serial port {path} is not allowed by the plugin's manifest"),
            ))
        };
        let (out_tx, out_rx) = mpsc::unbounded_channel::<Out>();
        let task = tokio::spawn(async move {
            let stream = match check.and_then(|()| serial::open(&path, baud)) {
                Ok(s) => s,
                Err(e) => {
                    send(Event::Closed {
                        conn,
                        error: Some(e),
                    })
                    .await;
                    return;
                }
            };
            send(Event::Connected {
                conn,
                certificate: None,
            })
            .await;
            pump(conn, stream, out_rx, send).await;
        });
        self.conns.insert(
            conn,
            Conn {
                out: out_tx,
                task: task.abort_handle(),
            },
        );
    }

    fn websocket(
        &mut self,
        conn: u32,
        url: String,
        headers: Vec<(String, String)>,
        tls: Option<Tls>,
    ) {
        if let Some(old) = self.conns.remove(&conn) {
            old.task.abort();
        }
        let send = self.event_sender();
        let check = net::target(&url).and_then(|t| self.permitted(&t.host, t.port));
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Out>();
        let task = tokio::spawn(async move {
            if let Err(e) = check {
                send(Event::Closed {
                    conn,
                    error: Some(e),
                })
                .await;
                return;
            }
            let (mut ws, certificate) = match net::websocket(&url, &headers, tls.as_ref()).await {
                Ok(w) => w,
                Err(e) => {
                    send(Event::Closed {
                        conn,
                        error: Some(e),
                    })
                    .await;
                    return;
                }
            };
            send(Event::Connected { conn, certificate }).await;
            let mut pinged = false;
            loop {
                let wait = if pinged { WS_PONG } else { WS_IDLE };
                tokio::select! {
                    msg = tokio::time::timeout(wait, ws.next()) => match msg {
                        Err(_) if !pinged => {
                            pinged = true;
                            if ws.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                                send(Event::Closed { conn, error: Some(net::err(ErrorKind::Io, "WebSocket closed")) }).await;
                                return;
                            }
                        }
                        Err(_) => {
                            send(Event::Closed { conn, error: Some(net::err(ErrorKind::Timeout, "the server stopped answering")) }).await;
                            return;
                        }
                        Ok(None) | Ok(Some(Ok(WsMessage::Close(_)))) => {
                            send(Event::Closed { conn, error: None }).await;
                            return;
                        }
                        Ok(Some(Ok(WsMessage::Text(text)))) => {
                            pinged = false;
                            send(Event::Message { conn, text: text.to_string() }).await;
                        }
                        Ok(Some(Ok(_))) => pinged = false,
                        Ok(Some(Err(e))) => {
                            send(Event::Closed { conn, error: Some(net::err(ErrorKind::Io, e.to_string())) }).await;
                            return;
                        }
                    },
                    out = out_rx.recv() => match out {
                        Some(Out::Text(t)) => {
                            if let Err(e) = ws.send(WsMessage::Text(t.into())).await {
                                send(Event::Closed { conn, error: Some(net::err(ErrorKind::Io, e.to_string())) }).await;
                                return;
                            }
                        }
                        Some(Out::Bytes(b)) => {
                            let _ = ws.send(WsMessage::Binary(b.into())).await;
                        }
                        None => {
                            let _ = ws.close(None).await;
                            return;
                        }
                    },
                }
            }
        });
        self.conns.insert(
            conn,
            Conn {
                out: out_tx,
                task: task.abort_handle(),
            },
        );
    }

    // Entities.

    fn warn_once(&mut self, key: String, message: String) {
        if self.warned.insert(key) {
            tracing::warn!("{}: {message}", self.instance);
        }
    }

    fn add_entity(&mut self, desc: EntityDesc) {
        let domain = desc.kind.domain();
        if !self.manifest.domains.iter().any(|d| d == domain) {
            self.warn_once(
                format!("domain:{domain}"),
                format!("may not create {domain} entities (not in its manifest)"),
            );
            return;
        }
        // Made again in the middle of a run: its last state is shown again, as the plugin sends
        // a state only when it changes, so it wouldn't come again.
        let mut replay = false;
        if let Some(old) = self.descs.get(&desc.key) {
            let mid_run = self.claimed.contains(&desc.key);
            self.claimed.insert(desc.key.clone());
            if *old == desc {
                // Re-added after a restart: keep the entity and its id.
                return;
            }
            // Its name, icon, device or kind changed (with the config, or a device's firmware
            // version): made again. The registry entry stays (with the user's changes), unless
            // the domain changed.
            if old.kind.domain() == domain {
                replay = mid_run;
                self.detach(&desc.key);
            } else {
                self.remove_entity(&desc.key);
            }
        }
        let mut info = EntityInfo::new(
            &self.manifest.id,
            &format!("{}:{}", self.instance, desc.key),
        )
        .name(&desc.name);
        if let Some(i) = &desc.icon {
            info = info.icon(i);
        }
        if desc.diagnostic {
            info = info.category(EntityCategory::Diagnostic);
        }
        if let Some(d) = &desc.device {
            let mut dev =
                DeviceInfo::new(&self.manifest.id, &format!("{}:{}", self.instance, d.key))
                    .name(&d.name);
            dev.manufacturer.clone_from(&d.manufacturer);
            dev.model.clone_from(&d.model);
            dev.sw_version.clone_from(&d.sw_version);
            dev.serial_number.clone_from(&d.serial_number);
            dev.suggested_area.clone_from(&d.room);
            info = info.device(dev);
        }
        let hass = self.hass.clone();
        let proxy = || PluginEntity {
            tx: self.entity_tx.clone(),
            key: desc.key.clone(),
        };
        let made = match &desc.kind {
            Kind::Light {
                brightness,
                color_temp_kelvin,
            } => {
                let features = match (brightness, color_temp_kelvin) {
                    (_, Some((min, max))) => LightFeatures::color_temp(*min, *max),
                    (true, None) => LightFeatures::brightness(),
                    (false, None) => LightFeatures::onoff(),
                };
                let mut handle = None;
                light::add(&hass, info, features, |h| {
                    handle = Some(h.clone());
                    Arc::new(proxy())
                })
                .map(|_| handle.map(Ent::Light))
            }
            Kind::Switch => {
                let mut handle = None;
                switch::add(&hass, info, |h| {
                    handle = Some(h.clone());
                    Arc::new(proxy())
                })
                .map(|_| handle.map(Ent::Switch))
            }
            Kind::BinarySensor { device_class } => {
                if let Some(c) = device_class {
                    info = info.device_class(c);
                }
                sensor::add_binary(&hass, info).map(|h| Some(Ent::Binary(h)))
            }
            Kind::Sensor {
                device_class,
                unit,
                state_class,
                precision,
            } => {
                if let Some(c) = device_class {
                    info = info.device_class(c);
                }
                let spec = SensorSpec {
                    unit_of_measurement: unit.clone(),
                    state_class: state_class.map(|c| match c {
                        StateClass::Measurement => sensor::StateClass::Measurement,
                        StateClass::Total => sensor::StateClass::Total,
                        StateClass::TotalIncreasing => sensor::StateClass::TotalIncreasing,
                    }),
                    precision: precision.map(usize::from),
                };
                sensor::add(&hass, info, spec).map(|h| Some(Ent::Sensor(h)))
            }
            Kind::Select { options } => {
                let mut handle = None;
                select::add(&hass, info, options.clone(), |h| {
                    handle = Some(h.clone());
                    Arc::new(proxy())
                })
                .map(|_| handle.map(Ent::Select))
            }
            Kind::Notify => {
                let mut handle = None;
                notify::add(&hass, info, |h| {
                    handle = Some(h.clone());
                    Arc::new(proxy())
                })
                .map(|_| handle.map(Ent::Notify))
            }
        };
        match made {
            Ok(Some(e)) => {
                self.hass
                    .mark_loaded(&format!("{}.{domain}", self.manifest.id));
                self.claimed.insert(desc.key.clone());
                self.entities.insert(desc.key.clone(), e);
                let key = desc.key.clone();
                self.descs.insert(key.clone(), desc);
                if replay {
                    // Through the new handle, so the new unit, options or name come with it.
                    match self.last.get(&key).cloned() {
                        Some(s) => self.update(&key, s),
                        None => {
                            if let Some(e) = self.entities.get(&key) {
                                e.entity().set_unavailable();
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => self.warn_once(
                format!("entity:{}", desc.key),
                format!("could not add {}: {e}", desc.name),
            ),
        }
    }

    /// Drop an entity's place in its domain, keeping its registry entry and its state, so it
    /// is made again with the same id and doesn't vanish in between (rules would see it go
    /// and come back).
    fn detach(&mut self, key: &str) {
        self.descs.remove(key);
        let Some(ent) = self.entities.remove(key) else {
            return;
        };
        let id = ent.entity().entity_id().to_string();
        self.forget(&ent, &id);
    }

    /// Take an entity out of its domain (the lights, switches, … it answers for).
    fn forget(&self, ent: &Ent, id: &str) {
        match ent {
            Ent::Light(_) => {
                light::remove(&self.hass, id);
            }
            Ent::Switch(_) => {
                switch::remove(&self.hass, id);
            }
            Ent::Select(_) => {
                select::remove(&self.hass, id);
            }
            Ent::Notify(_) => {
                notify::remove(&self.hass, id);
            }
            Ent::Binary(_) | Ent::Sensor(_) => {}
        }
    }

    fn remove_entity(&mut self, key: &str) {
        self.descs.remove(key);
        self.claimed.remove(key);
        self.last.remove(key);
        let Some(ent) = self.entities.remove(key) else {
            // Not added in this run: an entry an earlier run left in the registry.
            let uid = format!("{}:{key}", self.instance);
            let entries = self
                .hass
                .entities()
                .filter(|e| e.platform == self.manifest.id && e.unique_id == uid);
            for e in entries {
                let id = e.entity_id.to_string();
                if e.customised() {
                    tracing::info!(
                        "{}: {id} is no longer used, but you changed it, so it stays \
                         (unavailable) until you delete it",
                        self.instance
                    );
                } else if self.hass.remove_entity(&id).is_ok() {
                    tracing::info!("{}: removed {id}", self.instance);
                }
            }
            return;
        };
        let id = ent.entity().entity_id().to_string();
        // Out of its domain first, so service calls no longer reach the plugin for it.
        self.forget(&ent, &id);
        if self
            .hass
            .entities()
            .get(&id)
            .is_some_and(|e| e.customised())
        {
            // The user's renames and rooms aren't thrown away: the entry stays, unavailable,
            // until they delete it. Adding the key again later takes it over afresh.
            self.hass.release_entity(&id);
            tracing::info!(
                "{}: {id} is no longer used, but you changed it, so it stays (unavailable) \
                 until you delete it",
                self.instance
            );
            return;
        }
        ent.entity().remove();
        tracing::info!("{}: removed {id}", self.instance);
    }

    fn update(&mut self, key: &str, state: EntityState) {
        let Some(ent) = self.entities.get(key) else {
            self.warn_once(
                format!("unknown:{key}"),
                format!("published a state for {key}, which it never added"),
            );
            return;
        };
        self.last.insert(key.to_string(), state.clone());
        let ok = match (ent, state) {
            (
                Ent::Light(h),
                EntityState::Light {
                    on,
                    brightness,
                    color_temp_kelvin,
                },
            ) => {
                h.update(&LightState {
                    is_on: on,
                    brightness,
                    color_mode: None,
                    color_temp_kelvin,
                });
                true
            }
            (Ent::Switch(h), EntityState::On { on }) => {
                h.update(on);
                true
            }
            (Ent::Binary(h), EntityState::On { on }) => {
                h.set(on);
                true
            }
            (Ent::Sensor(h), EntityState::Number { value }) => {
                h.set(value.map_or(SensorValue::Unknown, SensorValue::Number));
                true
            }
            (Ent::Sensor(h), EntityState::Text { value }) => {
                h.set(value.map_or(SensorValue::Unknown, SensorValue::Text));
                true
            }
            (Ent::Select(h), EntityState::Text { value }) => {
                h.update(value.as_deref());
                true
            }
            _ => false,
        };
        if !ok {
            self.warn_once(
                format!("kind:{key}"),
                format!("published a state of the wrong kind for {key}"),
            );
        }
    }

    // Saved data.

    fn load(&self) -> Option<Json> {
        let text = std::fs::read_to_string(&self.storage).ok()?;
        match serde_json::from_str(&text) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(
                    "{}: ignoring unreadable saved data {}: {e}",
                    self.instance,
                    self.storage.display()
                );
                None
            }
        }
    }

    fn save(&self, data: &Json) {
        let text = match serde_json::to_string_pretty(data) {
            Ok(t) => t,
            Err(_) => return,
        };
        if let Err(e) = write_private(&self.storage, text.as_bytes()) {
            tracing::error!(
                "{}: could not save {}: {e}",
                self.instance,
                self.storage.display()
            );
        }
    }
}

/// Write a file readable by the owner only (it may hold tokens), atomically.
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Carry bytes between a stream and the plugin until either side ends.
async fn pump<F>(
    conn: u32,
    stream: Box<dyn net::Stream>,
    mut out_rx: mpsc::UnboundedReceiver<Out>,
    send: F,
) where
    F: Fn(Event) -> futures_util::future::BoxFuture<'static, ()>,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let mut buf = vec![0u8; 4096];
    loop {
        tokio::select! {
            n = rd.read(&mut buf) => match n {
                Ok(0) => {
                    send(Event::Closed { conn, error: None }).await;
                    return;
                }
                Ok(n) => send(Event::Received { conn, data: buf[..n].to_vec() }).await,
                Err(e) => {
                    send(Event::Closed { conn, error: Some(net::err(ErrorKind::Io, e.to_string())) }).await;
                    return;
                }
            },
            out = out_rx.recv() => match out {
                Some(Out::Bytes(b)) => {
                    if let Err(e) = wr.write_all(&b).await {
                        send(Event::Closed { conn, error: Some(net::err(ErrorKind::Io, e.to_string())) }).await;
                        return;
                    }
                }
                Some(Out::Text(_)) => {}
                None => return,
            },
        }
    }
}

/// The manifest's `host:port` patterns with `{key}` filled in from the config. A pattern whose
/// key is missing allows nothing, so a plugin with a default port lists it literally too
/// (`"{host}:{port}"` and `"{host}:23"`).
pub(crate) fn allowed(manifest: &Manifest, config: &Json) -> Vec<(String, String)> {
    manifest
        .network
        .iter()
        .filter_map(|p| fill(p, config))
        .filter_map(|f| {
            f.rsplit_once(':')
                .map(|(h, p)| (h.to_string(), p.to_string()))
        })
        .collect()
}

/// A manifest pattern with `{key}` (or `{key=default}`) filled in from the config; `None` when a
/// key without a default is missing.
pub(crate) fn fill(pattern: &str, config: &Json) -> Option<String> {
    let mut filled = String::new();
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        filled.push_str(&rest[..open]);
        let close = rest[open..].find('}')?;
        let (key, default) = match rest[open + 1..open + close].split_once('=') {
            Some((k, d)) => (k, Some(d)),
            None => (&rest[open + 1..open + close], None),
        };
        match enbygg_plugin::config_str(config, key) {
            Some(v) => filled.push_str(&v),
            None => filled.push_str(default?),
        }
        rest = &rest[open + close + 1..];
    }
    filled.push_str(rest);
    Some(filled)
}

/// What a light or switch of a plugin is to the core: commands go into the plugin's queue.
struct PluginEntity {
    tx: Arc<Mutex<mpsc::Sender<Msg>>>,
    key: String,
}

impl PluginEntity {
    async fn command(&self, command: Command) -> Result<(), ServiceError> {
        let tx = self.tx.lock().clone();
        tx.send(Msg::Command {
            entity: self.key.clone(),
            command,
        })
        .await
        .map_err(|_| ServiceError::Failed("the plugin is not running".into()))
    }
}

#[async_trait]
impl Light for PluginEntity {
    async fn turn_on(&self, p: TurnOn) -> Result<(), ServiceError> {
        self.command(Command::TurnOn {
            brightness: p.brightness,
            color_temp_kelvin: p.color_temp_kelvin,
            transition: p.transition,
        })
        .await
    }

    async fn turn_off(&self, transition: Option<f32>) -> Result<(), ServiceError> {
        self.command(Command::TurnOff { transition }).await
    }
}

#[async_trait]
impl Select for PluginEntity {
    async fn select_option(&self, option: &str) -> Result<(), ServiceError> {
        self.command(Command::SelectOption {
            option: option.to_string(),
        })
        .await
    }
}

#[async_trait]
impl Notify for PluginEntity {
    async fn send_message(&self, m: notify::Message) -> Result<(), ServiceError> {
        self.command(Command::SendMessage {
            message: m.message,
            title: m.title,
            data: Json::Object(m.data),
        })
        .await
    }
}

#[async_trait]
impl Switch for PluginEntity {
    async fn turn_on(&self) -> Result<(), ServiceError> {
        self.command(Command::TurnOn {
            brightness: None,
            color_temp_kelvin: None,
            transition: None,
        })
        .await
    }

    async fn turn_off(&self) -> Result<(), ServiceError> {
        self.command(Command::TurnOff { transition: None }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn manifest_patterns_take_config_values() {
        let m = Manifest::new("x", "X", "1")
            .network("{host}:{port}")
            .network("{host}:8443")
            .network("*:53");
        let a = allowed(&m, &json!({"host": "10.0.0.5"}));
        assert_eq!(
            a,
            [
                ("10.0.0.5".into(), "8443".into()),
                ("*".into(), "53".into())
            ]
        );
        let a = allowed(&m, &json!({"host": "hub", "port": 9000}));
        assert_eq!(a[0], ("hub".into(), "9000".into()));
        let m = Manifest::new("x", "X", "1").network("{host=127.0.0.1}:{port=1883}");
        assert_eq!(
            allowed(&m, &json!({})),
            [("127.0.0.1".into(), "1883".into())]
        );
        assert_eq!(
            allowed(&m, &json!({"host": "broker.lan"})),
            [("broker.lan".into(), "1883".into())]
        );
    }

    #[test]
    fn serial_patterns_allow_exactly_the_configured_port() {
        assert_eq!(
            fill("{serial}", &json!({"serial": "/dev/ttyACM0"})).as_deref(),
            Some("/dev/ttyACM0")
        );
        // Not configured: nothing is allowed.
        assert_eq!(fill("{serial}", &json!({"host": "10.0.0.2"})), None);
        assert_eq!(
            fill("{serial=/dev/ttyUSB0}", &json!({})).as_deref(),
            Some("/dev/ttyUSB0")
        );
    }
}
