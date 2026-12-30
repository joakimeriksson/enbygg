//! Runs the engine inside enbygg: feeds it entity states from the event bus, wakes it at its
//! deadlines, makes the service calls it asks for, loads rule files (and reloads them when
//! they change), and shows each program instance as an `automation.*` entity.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use enbygg_core::bus::{EVENT_ENTITY_REGISTRY_UPDATED, EVENT_STATE_CHANGED, EventData};
use enbygg_core::entity::{EntityHandle, EntityInfo};
use enbygg_core::service::{SupportsResponse, handler, target_entity_ids};
use enbygg_core::{Context, Hass, ServiceError};
use parking_lot::Mutex;
use serde_json::{Map, Value as Json, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::engine::{Command, Engine, EntityValue, InstanceInfo, Status};
use crate::value::Value;
use crate::vm::WallClock;
use crate::world::{Compiled, SourceCompiler, World, WorldEntity};
use crate::{Options, SourceError};

/// Where rules come from and how to compile them.
pub struct RulesConfig {
    /// Directory with `.st` and `.rules` files.
    pub dir: PathBuf,
    /// File for RETAIN variables.
    pub retain_file: PathBuf,
    pub compilers: Vec<Arc<dyn SourceCompiler>>,
    pub options: Options,
}

type Reply = oneshot::Sender<Result<Json, String>>;

enum Msg {
    Enable(Vec<String>, Option<bool>),
    Trigger(Vec<String>),
    Reload,
    Monitor(oneshot::Sender<Json>),
    /// The PLC manager's requests: answered with JSON or an error message.
    Manage(Manage, Reply),
}

enum Manage {
    Read {
        file: String,
    },
    Check {
        file: String,
        source: String,
    },
    Save {
        file: String,
        source: String,
    },
    Delete {
        file: String,
    },
    Write {
        path: String,
        value: Json,
    },
    Enable {
        key: String,
        enabled: bool,
    },
    Trigger {
        key: String,
    },
    /// Run a source (saved or not) against simulated devices; nothing real is touched.
    Simulate {
        file: String,
        source: String,
        inputs: Vec<crate::sim::SimInput>,
        until_ms: i64,
        start_ms: Option<i64>,
    },
}

/// The most recent things the rules did, newest last, for the PLC manager.
type Log = Arc<Mutex<VecDeque<Json>>>;
const LOG_LEN: usize = 300;

fn log(log: &Log, source: &str, kind: &str, text: impl Into<String>) {
    let mut l = log.lock();
    if l.len() >= LOG_LEN {
        l.pop_front();
    }
    l.push_back(json!({
        "ts": jiff::Timestamp::now().as_millisecond(),
        "source": source,
        "kind": kind,
        "text": text.into(),
    }));
}

/// A device another file also drives.
struct Conflict {
    entity: String,
    name: String,
    files: Vec<String>,
}

fn conflicts_json(c: &[Conflict]) -> Json {
    c.iter()
        .map(|c| json!({"entity": c.entity, "name": c.name, "files": c.files}))
        .collect()
}

#[derive(Default)]
struct FileState {
    stamp: Option<(SystemTime, u64)>,
    error: Option<SourceError>,
    /// Rules left out of the running version because of a problem.
    skipped: Vec<SourceError>,
    /// The devices the running version drives continuously (`while` rules, bound outputs).
    outputs: Vec<String>,
    st: Option<String>,
    /// The PLC node this file runs on, instead of in enbygg.
    node: Option<String>,
}

/// File → how its last deploy to a PLC node went.
type Deploys = Arc<Mutex<HashMap<String, Json>>>;

/// Map from `automation.*` entity id to instance key, shared with the service handlers.
type Keys = Arc<Mutex<HashMap<String, String>>>;

/// Start the rules engine. Call after integrations have registered their entities.
pub fn start(hass: &Hass, config: RulesConfig) {
    let (tx, rx) = mpsc::unbounded_channel();
    let keys: Keys = Arc::default();
    register_services(hass, &tx, &keys);
    // A renamed `automation.*` entity still turns its program on and off.
    let k = keys.clone();
    hass.on_entity_renamed(move |old, new| {
        let mut map = k.lock();
        if let Some(key) = map.remove(old) {
            map.insert(new.to_string(), key);
        }
    });
    hass.mark_loaded("automation");
    hass.mark_loaded("rules");
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let activity: Log = Arc::default();
    tokio::spawn(execute(hass.clone(), cmd_rx, activity.clone()));
    let tz = jiff::tz::TimeZone::get(&hass.config().time_zone)
        .unwrap_or_else(|_| jiff::tz::TimeZone::system());
    let mut engine = Engine::new();
    engine.set_retained(load_retained(&config.retain_file));
    let runner = Runner {
        hass: hass.clone(),
        engine,
        config,
        files: HashMap::new(),
        handles: HashMap::new(),
        published: HashMap::new(),
        keys,
        start: Instant::now(),
        tz,
        cmd_tx,
        cause: None,
        world_changed: false,
        saved_retain: HashMap::new(),
        log: activity,
        deploys: Deploys::default(),
    };
    tokio::spawn(runner.run(rx));
}

/// Makes the engine's service calls in order, one at a time.
async fn execute(hass: Hass, mut rx: mpsc::UnboundedReceiver<(Command, Context)>, activity: Log) {
    while let Some((cmd, ctx)) = rx.recv().await {
        let r = cmd.request;
        let mut data = r.data;
        if let Some(id) = r.entity_id {
            data.insert("entity_id".into(), json!(id));
        }
        if let Err(e) = hass
            .call_service(&r.domain, &r.service, data, ctx, false)
            .await
        {
            tracing::warn!("{}: {}.{} failed: {e}", cmd.source, r.domain, r.service);
            log(
                &activity,
                &cmd.source,
                "error",
                format!("{}.{} failed: {e}", r.domain, r.service),
            );
        }
    }
}

fn register_services(hass: &Hass, tx: &mpsc::UnboundedSender<Msg>, keys: &Keys) {
    let desc = |name: &str| json!({"name": name, "description": "", "fields": {}});
    let target = |keys: &Keys, data: &enbygg_core::ServiceData| -> Vec<String> {
        let map = keys.lock();
        target_entity_ids(data)
            .iter()
            .filter_map(|id| map.get(id).cloned())
            .collect()
    };
    for (service, enable) in [
        ("turn_on", Some(true)),
        ("turn_off", Some(false)),
        ("toggle", None),
    ] {
        let (tx, keys) = (tx.clone(), keys.clone());
        hass.register_service(
            "automation",
            service,
            desc(service),
            SupportsResponse::None,
            handler(move |call| {
                let (tx, keys) = (tx.clone(), keys.clone());
                async move {
                    let _ = tx.send(Msg::Enable(target(&keys, &call.data), enable));
                    Ok(None)
                }
            }),
        );
    }
    {
        let (tx, keys) = (tx.clone(), keys.clone());
        hass.register_service(
            "automation",
            "trigger",
            desc("Trigger"),
            SupportsResponse::None,
            handler(move |call| {
                let (tx, keys) = (tx.clone(), keys.clone());
                async move {
                    let _ = tx.send(Msg::Trigger(target(&keys, &call.data)));
                    Ok(None)
                }
            }),
        );
    }
    for domain in ["automation", "rules"] {
        let tx = tx.clone();
        hass.register_service(
            domain,
            "reload",
            desc("Reload"),
            SupportsResponse::None,
            handler(move |_| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send(Msg::Reload);
                    Ok(None)
                }
            }),
        );
    }
    for service in [
        "read", "check", "save", "delete", "write", "enable", "trigger", "simulate",
    ] {
        let tx = tx.clone();
        hass.register_service(
            "rules",
            service,
            json!({"name": service, "description": "Used by the PLC manager.", "fields": {}}),
            SupportsResponse::Only,
            handler(move |call| {
                let tx = tx.clone();
                async move {
                    let req = manage_request(service, &call.data).map_err(ServiceError::Invalid)?;
                    let (otx, orx) = oneshot::channel();
                    let _ = tx.send(Msg::Manage(req, otx));
                    match orx.await {
                        Ok(Ok(v)) => Ok(Some(v)),
                        Ok(Err(e)) => Err(ServiceError::Invalid(e)),
                        Err(_) => Err(ServiceError::Failed(
                            "the rules engine is not running".into(),
                        )),
                    }
                }
            }),
        );
    }
    let tx = tx.clone();
    hass.register_service(
        "rules",
        "monitor",
        json!({"name": "Monitor", "description": "Live values of every rule and program.", "fields": {}}),
        SupportsResponse::Only,
        handler(move |_| {
            let tx = tx.clone();
            async move {
                let (otx, orx) = oneshot::channel();
                let _ = tx.send(Msg::Monitor(otx));
                orx.await
                    .map(Some)
                    .map_err(|_| ServiceError::Failed("the rules engine is not running".into()))
            }
        }),
    );
}

/// Turn a `rules.*` service call into a request for the runner.
fn manage_request(service: &str, data: &enbygg_core::ServiceData) -> Result<Manage, String> {
    let text = |k: &str| -> Result<String, String> {
        data.get(k)
            .and_then(Json::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("{k} is required"))
    };
    Ok(match service {
        "read" => Manage::Read {
            file: text("file")?,
        },
        "check" => Manage::Check {
            file: text("file")?,
            source: text("source")?,
        },
        "save" => Manage::Save {
            file: text("file")?,
            source: text("source")?,
        },
        "delete" => Manage::Delete {
            file: text("file")?,
        },
        "write" => Manage::Write {
            path: text("path")?,
            value: data.get("value").cloned().ok_or("value is required")?,
        },
        "enable" => Manage::Enable {
            key: text("program")?,
            enabled: data.get("enabled").and_then(Json::as_bool).unwrap_or(true),
        },
        "trigger" => Manage::Trigger {
            key: text("program")?,
        },
        "simulate" => Manage::Simulate {
            file: text("file")?,
            source: text("source")?,
            inputs: data
                .get("inputs")
                .and_then(Json::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|i| {
                            Some(crate::sim::SimInput {
                                t: i.get("t")?.as_i64()? * 1000,
                                entity: i.get("entity")?.as_str()?.to_string(),
                                state: match i.get("state")? {
                                    Json::String(s) => s.clone(),
                                    other => other.to_string(),
                                },
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            until_ms: data.get("until").and_then(Json::as_i64).unwrap_or(60_000),
            start_ms: data.get("start_tod").and_then(Json::as_i64),
        },
        _ => return Err(format!("unknown request {service}")),
    })
}

struct Runner {
    hass: Hass,
    engine: Engine,
    config: RulesConfig,
    files: HashMap<String, FileState>,
    /// Instance key → its `automation.*` entity.
    handles: HashMap<String, EntityHandle>,
    /// Instance key → last published (state, attributes).
    published: HashMap<String, (String, Map<String, Json>)>,
    keys: Keys,
    start: Instant,
    tz: jiff::tz::TimeZone,
    cmd_tx: mpsc::UnboundedSender<(Command, Context)>,
    /// The context of the event that caused the current run.
    cause: Option<Context>,
    world_changed: bool,
    saved_retain: HashMap<String, Value>,
    log: Log,
    deploys: Deploys,
}

impl Runner {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        let mut bus = self.hass.bus().subscribe_lossless();
        if let Err(e) = std::fs::create_dir_all(&self.config.dir) {
            tracing::error!("rules: cannot create {}: {e}", self.config.dir.display());
        }
        self.scan_files(true);
        self.tick();
        let mut poll = tokio::time::interval(Duration::from_secs(2));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let sleep = match self.engine.next_deadline() {
                Some(us) => self.start + Duration::from_micros(us.max(0) as u64),
                None => Instant::now() + Duration::from_secs(3600),
            };
            let mut run = false;
            tokio::select! {
                ev = bus.recv() => {
                    let Some(ev) = ev else { return };
                    run |= self.on_event(&ev);
                    // Take everything that is already queued: one run sees the whole batch.
                    while let Ok(ev) = bus.try_recv() {
                        run |= self.on_event(&ev);
                    }
                }
                _ = tokio::time::sleep_until(sleep) => run = true,
                msg = rx.recv() => {
                    let Some(msg) = msg else { return };
                    run |= self.on_msg(msg);
                }
                _ = poll.tick() => {
                    run |= self.scan_files(false);
                    self.save_retained();
                }
            }
            if run || self.engine.has_pending() {
                self.tick();
            }
        }
    }

    fn on_event(&mut self, ev: &enbygg_core::Event) -> bool {
        if &*ev.event_type == "plc_node_program" {
            self.node_answered(ev);
            return false;
        }
        if &*ev.event_type == EVENT_ENTITY_REGISTRY_UPDATED {
            if let EventData::Json(d) = &ev.data
                && let (Some(old), Some(new)) = (
                    d.get("old_entity_id").and_then(Json::as_str),
                    d.get("entity_id").and_then(Json::as_str),
                )
                && self.engine.uses_entity(old)
            {
                let msg = format!(
                    "{old} is now called {new}: change it in the rules that use it, which see \
                     no {old} any more"
                );
                tracing::warn!("rules: {msg}");
                log(&self.log, "rules", "error", msg);
            }
            return false;
        }
        if &*ev.event_type != EVENT_STATE_CHANGED {
            return false;
        }
        let EventData::StateChanged {
            entity_id,
            old_state,
            new_state,
        } = &ev.data
        else {
            return false;
        };
        if old_state.is_none() || new_state.is_none() {
            self.world_changed = true;
        }
        // Entities no program reads or writes cost nothing; a file that starts using one is
        // given its current state when it loads.
        if !self.engine.uses_entity(entity_id.as_str()) {
            return false;
        }
        let used = self
            .engine
            .set_entity(entity_id.as_str(), new_state.as_deref().map(entity_value));
        if used {
            self.cause = Some(ev.context.clone());
        }
        used
    }

    fn on_msg(&mut self, msg: Msg) -> bool {
        let now = self.now();
        match msg {
            Msg::Enable(keys, enable) => {
                for k in keys {
                    let running = self.engine.status(&k) == Some(Status::Running);
                    self.engine.set_enabled(&k, enable.unwrap_or(!running), now);
                }
                self.publish();
                true
            }
            Msg::Trigger(keys) => {
                for k in keys {
                    self.engine.trigger(&k);
                }
                true
            }
            Msg::Reload => {
                for f in self.files.values_mut() {
                    f.stamp = None;
                }
                self.scan_files(false)
            }
            Msg::Monitor(reply) => {
                let files: Vec<Json> = {
                    let mut names: Vec<&String> = self.files.keys().collect();
                    names.sort();
                    names
                        .into_iter()
                        .map(|n| {
                            let f = &self.files[n];
                            json!({
                                "file": n,
                                "error": f.error.as_ref().map(ToString::to_string),
                                "skipped": f.skipped.iter().map(error_json).collect::<Vec<_>>(),
                                "conflicts": conflicts_json(&self.conflicts(n, &f.outputs)),
                                "structured_text": f.st,
                                "node": f.node,
                                "deploy": self.deploys.lock().get(n.as_str()).cloned(),
                            })
                        })
                        .collect()
                };
                let log: Vec<Json> = self.log.lock().iter().cloned().collect();
                let _ = reply.send(json!({
                    "files": files,
                    "units": self.engine.monitor(),
                    "log": log,
                    "now": jiff::Timestamp::now().as_millisecond(),
                }));
                false
            }
            Msg::Manage(req, reply) => {
                let (result, run) = self.manage(req, now);
                let _ = reply.send(result);
                run
            }
        }
    }

    /// The PLC manager's requests. Returns the answer and whether the engine should run.
    fn manage(&mut self, req: Manage, now: i64) -> (Result<Json, String>, bool) {
        match req {
            Manage::Read { file } => (
                self.file_path(&file).and_then(|p| {
                    std::fs::read_to_string(&p)
                        .map(|source| json!({"file": file, "source": source}))
                        .map_err(|e| format!("cannot read {file}: {e}"))
                }),
                false,
            ),
            Manage::Check { file, source } => {
                let r = self.file_path(&file).and_then(|p| {
                    let compiler = self
                        .compiler_for(&p)
                        .ok_or_else(|| format!("{file}: not a .rules or .st file"))?;
                    let world = self.world();
                    Ok(
                        match compiler.compile(&source, &world, &self.config.options) {
                            Ok(c) => json!({
                                "ok": true,
                                "programs": c.unit.instances.len(),
                                "structured_text": c.structured_text,
                                "skipped": c.skipped.iter().map(error_json).collect::<Vec<_>>(),
                                "conflicts": conflicts_json(&self.conflicts(
                                    &file,
                                    &crate::sim::bound_entities(&c.unit).1,
                                )),
                            }),
                            Err(e) => json!({"ok": false, "error": error_json(&e)}),
                        },
                    )
                });
                (r, false)
            }
            Manage::Simulate {
                file,
                source,
                inputs,
                until_ms,
                start_ms,
            } => {
                let r = self.file_path(&file).and_then(|p| {
                    let compiler = self
                        .compiler_for(&p)
                        .ok_or_else(|| format!("{file}: not a .rules or .st file"))?;
                    let world = self.world();
                    let unit = compiler
                        .compile(&source, &world, &self.config.options)
                        .map_err(|e| format!("line {}: {}", e.line, e.message))?
                        .unit;
                    let states = self.hass.states();
                    let (ins, outs) =
                        crate::sim::shown_entities(&unit, |id| states.get(id).is_some());
                    let mut initial = std::collections::BTreeMap::new();
                    for id in ins.iter().chain(&outs) {
                        if let Some(s) = states.get(id) {
                            initial.insert(id.clone(), entity_value(&s));
                        }
                    }
                    let (clock, _) = self.wall();
                    let setup = crate::sim::SimSetup {
                        start_tod: start_ms.map_or(clock.tod, |ms| ms * 1000),
                        weekday: clock.weekday,
                        initial,
                        inputs,
                        until: until_ms.saturating_mul(1000),
                    };
                    let names: Map<String, Json> = ins
                        .iter()
                        .chain(&outs)
                        .map(|id| {
                            let name = states
                                .get(id)
                                .and_then(|s| {
                                    s.attributes
                                        .get("friendly_name")
                                        .and_then(Json::as_str)
                                        .map(str::to_string)
                                })
                                .unwrap_or_else(|| id.clone());
                            (id.clone(), json!(name))
                        })
                        .collect();
                    let start = setup.start_tod / 1000;
                    let mut out = crate::sim::simulate(unit, &setup).to_json();
                    out["inputs"] = json!(ins);
                    out["outputs"] = json!(outs);
                    out["names"] = Json::Object(names);
                    out["initial"] = json!(
                        setup
                            .initial
                            .iter()
                            .map(|(k, v)| (k.clone(), json!(v.state)))
                            .collect::<Map<String, Json>>()
                    );
                    out["start_tod"] = json!(start);
                    Ok(out)
                });
                (r, false)
            }
            Manage::Save { file, source } => {
                let path = match self.file_path(&file) {
                    Ok(p) => p,
                    Err(e) => return (Err(e), false),
                };
                let Some(compiler) = self.compiler_for(&path) else {
                    return (Err(format!("{file}: not a .rules or .st file")), false);
                };
                let tmp = path.with_extension("saving");
                let written =
                    std::fs::write(&tmp, &source).and_then(|()| std::fs::rename(&tmp, &path));
                if let Err(e) = written {
                    let _ = std::fs::remove_file(&tmp);
                    return (Err(format!("cannot save {file}: {e}")), false);
                }
                let loaded = self.load_file(&file, &path, compiler.as_ref(), false, false);
                let state = self.files.entry(file.clone()).or_default();
                state.stamp = std::fs::metadata(&path)
                    .ok()
                    .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()));
                let error = state.error.clone();
                let skipped = state.skipped.clone();
                match &error {
                    None if skipped.is_empty() => {
                        log(&self.log, &file, "info", "saved and running");
                    }
                    None => log(
                        &self.log,
                        &file,
                        "error",
                        format!(
                            "saved and running, without {} rule{} with a problem",
                            skipped.len(),
                            if skipped.len() == 1 { "" } else { "s" }
                        ),
                    ),
                    Some(e) => log(
                        &self.log,
                        &file,
                        "error",
                        format!("saved, but not running: {e}"),
                    ),
                }
                self.publish();
                (
                    Ok(json!({
                        "ok": error.is_none(),
                        "error": error.as_ref().map(error_json),
                        "skipped": skipped.iter().map(error_json).collect::<Vec<_>>(),
                        "running": loaded,
                    })),
                    loaded,
                )
            }
            Manage::Delete { file } => {
                let r = self.file_path(&file).and_then(|p| {
                    std::fs::remove_file(&p).map_err(|e| format!("cannot delete {file}: {e}"))
                });
                if r.is_err() {
                    return (r.map(|()| Json::Null), false);
                }
                self.files.remove(&file);
                let removed = self.engine.remove(&file);
                log(&self.log, &file, "info", "deleted");
                self.publish();
                (Ok(json!({"ok": true})), removed)
            }
            Manage::Write { path, value } => match self.engine.write_var(&path, &value) {
                Ok(stored) => {
                    let (unit, rest) = path.split_once('/').unwrap_or((&path, ""));
                    log(&self.log, unit, "write", format!("{rest} := {stored}"));
                    (Ok(json!({"ok": true, "value": stored})), true)
                }
                Err(e) => (Err(e), false),
            },
            Manage::Enable { key, enabled } => {
                if !self.engine.set_enabled(&key, enabled, now) {
                    return (Err(format!("no program {key}")), false);
                }
                log(
                    &self.log,
                    &key,
                    "info",
                    if enabled { "started" } else { "stopped" },
                );
                self.publish();
                (Ok(json!({"ok": true})), true)
            }
            Manage::Trigger { key } => {
                if !self.engine.trigger(&key) {
                    return (Err(format!("no program {key}")), false);
                }
                log(&self.log, &key, "info", "run once by hand");
                (Ok(json!({"ok": true})), true)
            }
        }
    }

    /// A rule file's path in the rules directory. Only plain names with a known extension:
    /// no folders, no hidden files.
    fn file_path(&self, file: &str) -> Result<PathBuf, String> {
        let ok_chars = file
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '));
        if file.is_empty() || file.starts_with('.') || !ok_chars || file.len() > 100 {
            return Err(format!(
                "{file:?} is not a valid file name: use letters, digits, spaces, - and _"
            ));
        }
        let path = self.config.dir.join(file);
        if self.compiler_for(&path).is_none() {
            return Err(format!(
                "{file}: name it .rules (easy rules) or .st (Structured Text)"
            ));
        }
        Ok(path)
    }

    fn now(&self) -> i64 {
        self.start.elapsed().as_micros() as i64
    }

    fn wall(&self) -> (WallClock, i64) {
        let ts = jiff::Timestamp::now();
        let z = ts.to_zoned(self.tz.clone());
        let t = z.time();
        let tod = (i64::from(t.hour()) * 3600 + i64::from(t.minute()) * 60 + i64::from(t.second()))
            * 1_000_000
            + i64::from(t.subsec_nanosecond()) / 1000;
        let weekday = z.weekday().to_monday_one_offset() as u8;
        (WallClock { tod, weekday }, ts.as_microsecond())
    }

    /// Run what is due and hand the resulting service calls to the executor.
    fn tick(&mut self) {
        let (clock, wall) = self.wall();
        let commands = self.engine.run(self.now(), clock, wall);
        let parent = self.cause.take().unwrap_or_else(|| Context::new(None));
        for c in commands {
            let r = &c.request;
            let what = match &r.entity_id {
                Some(id) => format!("{}.{} {id}", r.domain, r.service),
                None => format!("{}.{}", r.domain, r.service),
            };
            log(&self.log, &c.source, "action", what);
            tracing::debug!(
                "{}: {}.{} {:?}",
                c.source,
                c.request.domain,
                c.request.service,
                c.request.entity_id
            );
            let _ = self.cmd_tx.send((c, parent.child()));
        }
        self.publish();
    }

    /// Load new and changed files, unload deleted ones. Returns whether anything changed.
    fn scan_files(&mut self, first: bool) -> bool {
        let entries = match std::fs::read_dir(&self.config.dir) {
            Ok(e) => e,
            Err(_) => return false,
        };
        let mut seen = Vec::new();
        let mut changed = false;
        let retry = std::mem::take(&mut self.world_changed);
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(compiler) = self.compiler_for(&path) else {
                continue;
            };
            seen.push(name.clone());
            let stamp = entry
                .metadata()
                .ok()
                .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()));
            let state = self.files.entry(name.clone()).or_default();
            let failed = state.error.is_some() || !state.skipped.is_empty();
            let unchanged = state.stamp == stamp;
            if unchanged && !(retry && failed) {
                continue;
            }
            state.stamp = stamp;
            changed |= self.load_file(&name, &path, compiler.as_ref(), first, unchanged);
        }
        let gone: Vec<String> = self
            .files
            .keys()
            .filter(|k| !seen.contains(k))
            .cloned()
            .collect();
        for name in gone {
            self.files.remove(&name);
            if self.engine.remove(&name) {
                tracing::info!("rules: unloaded {name}");
                changed = true;
            }
        }
        if changed {
            self.publish();
        }
        changed
    }

    fn compiler_for(&self, path: &Path) -> Option<Arc<dyn SourceCompiler>> {
        let ext = path.extension()?.to_str()?;
        self.config
            .compilers
            .iter()
            .find(|c| c.extensions().contains(&ext))
            .cloned()
    }

    /// A PLC node answered a program: say so for the files that are for it.
    fn node_answered(&mut self, ev: &enbygg_core::Event) {
        let EventData::Json(d) = &ev.data else {
            return;
        };
        let text = |k: &str| {
            d.get(k)
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let (id, name) = (text("node"), text("name"));
        let ok = d.get("ok").and_then(Json::as_bool).unwrap_or(false);
        let shown = if name.is_empty() {
            id.clone()
        } else {
            name.clone()
        };
        let at = jiff::Timestamp::now().as_millisecond();
        for (file, f) in &self.files {
            let Some(node) = &f.node else { continue };
            if !node.eq_ignore_ascii_case(&id) && !node.eq_ignore_ascii_case(&name) {
                continue;
            }
            let status = if ok {
                log(&self.log, file, "info", format!("running on {shown}"));
                json!({"node": node, "state": "deployed", "at": at})
            } else {
                let why = format!("{shown} refused it: {}", text("error"));
                log(&self.log, file, "error", why.clone());
                json!({"node": node, "state": "failed", "error": why, "at": at})
            };
            self.deploys.lock().insert(file.clone(), status);
        }
    }

    /// A file for a PLC node: checked here, then sent to the node, which runs it.
    fn deploy_file(&mut self, name: &str, src: &str, node: String) -> bool {
        let unloaded = self.engine.unit_names().iter().any(|u| u == name);
        if unloaded {
            self.engine.remove(name);
        }
        let state = self.files.entry(name.to_string()).or_default();
        state.node = Some(node.clone());
        state.skipped.clear();
        state.outputs.clear();
        state.st = None;
        if let Err(e) = crate::compile_st(src, &self.config.options) {
            if state.error.as_ref() != Some(&e) {
                tracing::error!("rules: {name}, {e}; not sent to {node}");
                log(&self.log, name, "error", format!("{e}; not sent to {node}"));
            }
            state.error = Some(e);
            return unloaded;
        }
        state.error = None;
        self.deploys.lock().insert(
            name.to_string(),
            json!({"node": node, "state": "sending", "at": jiff::Timestamp::now().as_millisecond()}),
        );
        let (hass, deploys, activity) = (self.hass.clone(), self.deploys.clone(), self.log.clone());
        let (file, source) = (name.to_string(), src.to_string());
        tokio::spawn(async move {
            let mut data = Map::new();
            data.insert("node".into(), json!(node));
            data.insert("name".into(), json!(file.trim_end_matches(".st")));
            data.insert("source".into(), json!(source));
            let r = if hass.services().has("plc_nodes", "deploy") {
                hass.call_service("plc_nodes", "deploy", data, Context::default(), true)
                    .await
                    .map_err(|e| e.to_string())
            } else {
                Err("PLC nodes are off: add a [plc_nodes] section to enbygg.toml".into())
            };
            let at = jiff::Timestamp::now().as_millisecond();
            let status = match &r {
                Ok(Some(v)) if v["waiting"].is_string() => {
                    let why = v["waiting"].as_str().unwrap_or_default();
                    tracing::info!("rules: {file}: {why}");
                    log(&activity, &file, "info", why.to_string());
                    json!({"node": node, "state": "waiting", "error": why, "at": at})
                }
                Ok(_) => {
                    tracing::info!("rules: {file} deployed to {node}");
                    log(&activity, &file, "info", format!("deployed to {node}"));
                    json!({"node": node, "state": "deployed", "at": at})
                }
                Err(e) => {
                    tracing::warn!("rules: {file}, deploying to {node}: {e}");
                    log(
                        &activity,
                        &file,
                        "error",
                        format!("not deployed to {node}: {e}"),
                    );
                    json!({"node": node, "state": "failed", "error": e, "at": at})
                }
            };
            deploys.lock().insert(file, status);
        });
        unloaded
    }

    fn load_file(
        &mut self,
        name: &str,
        path: &Path,
        compiler: &dyn SourceCompiler,
        first: bool,
        retry: bool,
    ) -> bool {
        let src = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("rules: cannot read {name}: {e}");
                return false;
            }
        };
        if name.ends_with(".st")
            && let Some(node) = crate::node_target(&src)
        {
            return self.deploy_file(name, &src, node);
        }
        let world = self.world();
        let result = compiler.compile(&src, &world, &self.config.options);
        let now = self.now();
        let state = self.files.entry(name.to_string()).or_default();
        match result {
            Ok(Compiled {
                unit,
                structured_text: st,
                skipped,
            }) => {
                // New devices appeared, but a skipped rule still can't find what it needs: keep
                // the running version (and its timers) as it is.
                if retry && state.error.is_none() && skipped == state.skipped {
                    return false;
                }
                for e in &skipped {
                    if !state.skipped.contains(e) {
                        tracing::warn!("rules: {name}, {e}; this rule is left out, the others run");
                        log(
                            &self.log,
                            name,
                            "error",
                            format!("{e}; this rule is left out, the others run"),
                        );
                    }
                }
                state.skipped = skipped;
                let outputs = crate::sim::bound_entities(&unit).1;
                let n = unit.instances.len();
                self.engine.load(name, unit, now);
                let before = std::mem::replace(
                    &mut self.files.entry(name.to_string()).or_default().outputs,
                    outputs.clone(),
                );
                for c in self.conflicts(name, &outputs) {
                    if !before.contains(&c.entity) {
                        let msg = format!(
                            "{} is also controlled by {}: the programs will fight over it",
                            c.name,
                            c.files.join(" and ")
                        );
                        tracing::warn!("rules: {name}, {msg}");
                        log(&self.log, name, "error", msg);
                    }
                }
                let state = self.files.entry(name.to_string()).or_default();
                for s in self.hass.states().all() {
                    if self.engine.uses_entity(s.entity_id.as_str()) {
                        self.engine
                            .set_entity(s.entity_id.as_str(), Some(entity_value(&s)));
                    }
                }
                state.error = None;
                state.st = st;
                if !first {
                    log(
                        &self.log,
                        name,
                        "info",
                        format!("reloaded ({n} program{})", if n == 1 { "" } else { "s" }),
                    );
                }
                tracing::info!(
                    "rules: {} {name} ({n} program{})",
                    if first { "loaded" } else { "reloaded" },
                    if n == 1 { "" } else { "s" }
                );
                true
            }
            Err(e) => {
                let kept = if self.engine.unit_names().iter().any(|u| u == name) {
                    "; the previous version keeps running"
                } else {
                    ""
                };
                // A retry after new entities appeared repeats unchanged errors: say them once.
                if state.error.as_ref() != Some(&e) {
                    tracing::error!("rules: {name}, {e}{kept}");
                    log(&self.log, name, "error", format!("{e}{kept}"));
                }
                state.error = Some(e);
                false
            }
        }
    }

    /// Devices in `outputs` that other files also drive continuously.
    fn conflicts(&self, file: &str, outputs: &[String]) -> Vec<Conflict> {
        let states = self.hass.states();
        outputs
            .iter()
            .filter_map(|e| {
                let mut files: Vec<String> = self
                    .files
                    .iter()
                    .filter(|(n, f)| n.as_str() != file && f.outputs.contains(e))
                    .map(|(n, _)| n.clone())
                    .collect();
                if files.is_empty() {
                    return None;
                }
                files.sort();
                let name = states
                    .get(e)
                    .and_then(|s| {
                        s.attributes
                            .get("friendly_name")
                            .and_then(Json::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| e.clone());
                Some(Conflict {
                    entity: e.clone(),
                    name,
                    files,
                })
            })
            .collect()
    }

    fn world(&self) -> World {
        World {
            entities: self
                .hass
                .states()
                .all()
                .iter()
                .map(|s| WorldEntity {
                    entity_id: s.entity_id.as_str().to_string(),
                    name: s
                        .attributes
                        .get("friendly_name")
                        .and_then(Json::as_str)
                        .map(str::to_string),
                    device_class: s
                        .attributes
                        .get("device_class")
                        .and_then(Json::as_str)
                        .map(str::to_string),
                    state: s.state.clone(),
                    area: self
                        .hass
                        .entities()
                        .get(s.entity_id.as_str())
                        .and_then(|e| self.hass.area_of(&e))
                        .and_then(|a| self.hass.areas().get(&a))
                        .map(|a| a.name),
                    options: s
                        .attributes
                        .get("options")
                        .and_then(Json::as_array)
                        .map(|o| {
                            o.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect(),
        }
    }

    /// Bring the `automation.*` entities in line with the engine's instances.
    fn publish(&mut self) {
        let infos = self.engine.instances();
        let live: Vec<String> = infos.iter().map(|i| i.key.clone()).collect();
        let stale: Vec<String> = self
            .handles
            .keys()
            .filter(|k| !live.contains(k))
            .cloned()
            .collect();
        for k in stale {
            if let Some(h) = self.handles.remove(&k) {
                self.hass
                    .states()
                    .remove(h.entity_id().as_str(), Context::default());
                self.keys.lock().remove(h.entity_id().as_str());
            }
            self.published.remove(&k);
        }
        for info in infos {
            let (state, attrs) = automation_state(&info, self.files.get(&info.unit));
            if self.published.get(&info.key) == Some(&(state.clone(), attrs.clone())) {
                continue;
            }
            let handle = match self.handles.get(&info.key) {
                Some(h) => h.clone(),
                None => {
                    let name = info.title.clone().unwrap_or_else(|| info.name.clone());
                    let entity = EntityInfo::new("rules", &info.key).name(&name);
                    match EntityHandle::register(&self.hass, "automation", entity) {
                        Ok(h) => {
                            self.keys
                                .lock()
                                .insert(h.entity_id().as_str().to_string(), info.key.clone());
                            self.handles.insert(info.key.clone(), h.clone());
                            h
                        }
                        Err(e) => {
                            tracing::warn!("rules: no entity for {}: {e}", info.key);
                            continue;
                        }
                    }
                }
            };
            handle.write(&state, attrs.clone());
            self.published.insert(info.key.clone(), (state, attrs));
        }
    }

    fn save_retained(&mut self) {
        let now = self.engine.retained();
        if now == self.saved_retain {
            return;
        }
        let data: Map<String, Json> = now.iter().map(|(k, v)| (k.clone(), v.to_json())).collect();
        let body = json!({"version": 1, "data": data}).to_string();
        let tmp = self.config.retain_file.with_extension("tmp");
        let ok =
            std::fs::create_dir_all(self.config.retain_file.parent().unwrap_or(Path::new(".")))
                .and_then(|()| std::fs::write(&tmp, body))
                .and_then(|()| std::fs::rename(&tmp, &self.config.retain_file));
        match ok {
            Ok(()) => self.saved_retain = now,
            Err(e) => tracing::warn!("rules: cannot save RETAIN variables: {e}"),
        }
    }
}

fn error_json(e: &SourceError) -> Json {
    json!({"line": e.line, "col": e.col, "message": e.message})
}

fn entity_value(s: &enbygg_core::State) -> EntityValue {
    EntityValue {
        state: s.state.clone(),
        attributes: s.attributes.clone(),
    }
}

fn automation_state(info: &InstanceInfo, file: Option<&FileState>) -> (String, Map<String, Json>) {
    let mut a = Map::new();
    a.insert("id".into(), json!(info.key));
    a.insert("mode".into(), json!("single"));
    a.insert("current".into(), json!(0));
    a.insert(
        "last_triggered".into(),
        match info.last_action {
            Some(us) => json!(enbygg_core::Timestamp::from_micros(us).to_iso()),
            None => Json::Null,
        },
    );
    a.insert("source".into(), json!(info.unit));
    a.insert("program".into(), json!(info.name));
    a.insert("task".into(), json!(info.task.name));
    if let Some(e) = file.and_then(|f| f.error.as_ref()) {
        a.insert("file_error".into(), json!(e.to_string()));
    }
    let state = match &info.status {
        Status::Running => "on",
        Status::Stopped => "off",
        Status::Faulted(f) => {
            a.insert("error".into(), json!(f.to_string()));
            "unavailable"
        }
    };
    (state.to_string(), a)
}

fn load_retained(path: &Path) -> HashMap<String, Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(Json::Object(root)) = serde_json::from_str::<Json>(&text) else {
        tracing::warn!(
            "rules: {} is not valid; RETAIN values start fresh",
            path.display()
        );
        return HashMap::new();
    };
    let Some(Json::Object(data)) = root.get("data") else {
        return HashMap::new();
    };
    data.iter()
        .filter_map(|(k, v)| {
            let value = match v {
                Json::Bool(b) => Value::Bool(*b),
                Json::Number(n) if n.is_i64() => Value::Int(n.as_i64()?),
                Json::Number(n) => Value::Real(n.as_f64()?),
                Json::String(s) => Value::Str(Arc::from(s.as_str())),
                _ => return None,
            };
            Some((k.clone(), value))
        })
        .collect()
}
