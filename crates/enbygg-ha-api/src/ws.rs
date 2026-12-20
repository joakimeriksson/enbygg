//! The WebSocket API (`/api/websocket`): HA's auth handshake, commands, subscriptions and the
//! compressed `subscribe_entities` stream.
//!
//! One task per connection. It waits on the socket, the event bus (lossy: a client that falls
//! behind is disconnected and resyncs on reconnect), results of commands it spawned, and
//! frontend-data changes. Outgoing messages are batched per wake-up and sent as one JSON array
//! when the client asked for `coalesce_messages`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use enbygg_core::bus::{Event, EventData};
use enbygg_core::{Context, EntityId, State as EntityState, merge_target};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::auth::User;
use crate::data::DataChange;
use crate::{AppState, HA_VERSION, frontend};

const MAX_MESSAGE: usize = 4 << 20;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn handler(ws: WebSocketUpgrade, State(app): State<AppState>) -> Response {
    ws.max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| run(app, socket))
}

async fn run(app: AppState, mut socket: WebSocket) {
    let Some(user) = authenticate(&app, &mut socket).await else {
        return;
    };
    let (tasks_tx, tasks_rx) = mpsc::unbounded_channel();
    let conn = Conn {
        app,
        user,
        coalesce: false,
        subs: HashMap::new(),
        outbox: Vec::new(),
        tasks: tasks_tx,
    };
    conn.serve(socket, tasks_rx).await;
}

async fn send_json(socket: &mut WebSocket, v: &Value) -> Result<(), axum::Error> {
    socket.send(Message::Text(v.to_string().into())).await
}

async fn authenticate(app: &AppState, socket: &mut WebSocket) -> Option<User> {
    send_json(
        socket,
        &json!({"type": "auth_required", "ha_version": HA_VERSION}),
    )
    .await
    .ok()?;
    let msg = tokio::time::timeout(AUTH_TIMEOUT, socket.recv())
        .await
        .ok()??
        .ok()?;
    let Message::Text(text) = msg else {
        return None;
    };
    let v: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
    let user = (v["type"] == "auth")
        .then(|| v["access_token"].as_str())
        .flatten()
        .and_then(|t| app.auth.validate(t));
    match user {
        Some(u) => {
            send_json(
                socket,
                &json!({"type": "auth_ok", "ha_version": HA_VERSION}),
            )
            .await
            .ok()?;
            Some(u)
        }
        None => {
            let _ = send_json(
                socket,
                &json!({"type": "auth_invalid", "message": "Invalid access token or password"}),
            )
            .await;
            None
        }
    }
}

enum Sub {
    /// `subscribe_events`, optionally for one event type.
    Events(Option<String>),
    /// `subscribe_entities`, optionally for some entity ids.
    Entities(Option<HashSet<String>>),
    /// `frontend/subscribe_user_data` (`Some(user)`) or `subscribe_system_data` (`None`).
    Data { user: Option<String>, key: String },
    /// `history/stream`: live changes of some entities, held back until the past is sent.
    History(HistoryStream),
    /// Subscriptions that have nothing to report yet in M0.
    Passive,
}

struct HistoryStream {
    entities: HashSet<String>,
    no_attributes: bool,
    /// Only state changes (`significant_changes_only` or `minimal_response`).
    significant: bool,
    end: Option<i64>,
    ready: bool,
    queued: Vec<Value>,
}

/// What a spawned task sends back.
enum Done {
    Send(Vec<Value>),
    /// A history stream's past: send it, then what queued meanwhile.
    StreamPast {
        sub: u64,
        msg: Value,
    },
}

struct Conn {
    app: AppState,
    user: User,
    coalesce: bool,
    subs: HashMap<u64, Sub>,
    outbox: Vec<Value>,
    tasks: mpsc::UnboundedSender<Done>,
}

fn result(id: u64, result: Value) -> Value {
    json!({"id": id, "type": "result", "success": true, "result": result})
}

fn error(id: u64, code: &str, message: &str) -> Value {
    json!({"id": id, "type": "result", "success": false, "error": {"code": code, "message": message}})
}

fn event(id: u64, event: Value) -> Value {
    json!({"id": id, "type": "event", "event": event})
}

/// A live change for a `history/stream` subscriber, as HA's `_forward_state_events_filtered`
/// and `_events_to_compressed_states` send it.
fn stream_event(ev: &Event, st: &HistoryStream) -> Option<Value> {
    let EventData::StateChanged {
        entity_id,
        old_state: Some(old),
        new_state: Some(new),
    } = &ev.data
    else {
        return None;
    };
    if !st.entities.contains(entity_id.as_str()) {
        return None;
    }
    if st.end.is_some_and(|end| new.last_updated.as_millis() > end) {
        return None;
    }
    if st.significant
        && new.state == old.state
        && !crate::history::SIGNIFICANT.contains(&entity_id.domain())
    {
        return None;
    }
    Some(json!({"states": {entity_id.as_str(): [crate::history::live_row(new, st.no_attributes)]}}))
}

fn single(key: &str, inner: Value) -> Value {
    let mut m = Map::new();
    m.insert(key.to_string(), inner);
    Value::Object(m)
}

impl Conn {
    async fn serve(mut self, mut socket: WebSocket, mut tasks: mpsc::UnboundedReceiver<Done>) {
        let mut bus = self.app.hass.bus().subscribe();
        let mut data_changes = self.app.data.subscribe();
        loop {
            tokio::select! {
                biased;
                ev = bus.recv() => match ev {
                    Ok(ev) => self.on_event(&ev),
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!(user = %self.user.name, "client fell {n} events behind; disconnecting");
                        break;
                    }
                    Err(RecvError::Closed) => break,
                },
                Some(done) = tasks.recv() => self.on_done(done),
                frame = socket.recv() => match frame {
                    Some(Ok(Message::Text(text))) => self.on_text(text.as_str()),
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
                Ok(change) = data_changes.recv() => self.on_data_change(&change),
            }
            if self.flush(&mut socket).await.is_err() {
                break;
            }
        }
    }

    async fn flush(&mut self, socket: &mut WebSocket) -> Result<(), axum::Error> {
        if self.outbox.is_empty() {
            return Ok(());
        }
        let out = std::mem::take(&mut self.outbox);
        if self.coalesce && out.len() > 1 {
            return send_json(socket, &Value::Array(out)).await;
        }
        for msg in &out {
            send_json(socket, msg).await?;
        }
        Ok(())
    }

    fn on_event(&mut self, ev: &Arc<Event>) {
        let mut as_json: Option<Value> = None;
        for (id, sub) in &mut self.subs {
            match sub {
                Sub::Events(filter) => {
                    if filter.as_deref().is_none_or(|t| t == &*ev.event_type) {
                        let j = as_json.get_or_insert_with(|| ev.to_json());
                        self.outbox.push(event(*id, j.clone()));
                    }
                }
                Sub::Entities(filter) => {
                    if let Some(e) = entities_event(ev, filter.as_ref()) {
                        self.outbox.push(event(*id, e));
                    }
                }
                Sub::History(st) => {
                    if let Some(row) = stream_event(ev, st) {
                        let msg = event(*id, row);
                        if st.ready {
                            self.outbox.push(msg);
                        } else {
                            st.queued.push(msg);
                        }
                    }
                }
                Sub::Data { .. } | Sub::Passive => {}
            }
        }
    }

    fn on_done(&mut self, done: Done) {
        match done {
            Done::Send(msgs) => self.outbox.extend(msgs),
            Done::StreamPast { sub, msg } => {
                if let Some(Sub::History(st)) = self.subs.get_mut(&sub) {
                    self.outbox.push(msg);
                    self.outbox.append(&mut st.queued);
                    st.ready = true;
                }
            }
        }
    }

    /// `history/stream`: the past as one event, then live changes until `end_time`.
    fn history_stream(&mut self, id: u64, msg: &Map<String, Value>) {
        let a = match crate::history::HistoryArgs::parse(msg) {
            Ok(a) => a,
            Err((code, m)) => {
                self.outbox.push(error(id, code, &m));
                return;
            }
        };
        let now = enbygg_core::Timestamp::now().as_millis();
        if a.start > now {
            self.outbox
                .push(error(id, "invalid_start_time", "Invalid start_time"));
            return;
        }
        if a.end.is_some_and(|e| e < a.start) {
            self.outbox
                .push(error(id, "invalid_end_time", "Invalid end_time"));
            return;
        }
        let secs = |ms: i64| ms as f64 / 1000.0;
        let past_event = move |states: Value, a: &crate::history::HistoryArgs, upto: i64| {
            let end = crate::history::last_lu(&states).unwrap_or(secs(upto));
            event(
                id,
                json!({"states": states, "start_time": secs(a.start), "end_time": end}),
            )
        };
        self.outbox.push(result(id, Value::Null));
        let Some(h) = self
            .app
            .history
            .clone()
            .filter(|_| !a.entity_ids.is_empty())
        else {
            self.outbox
                .push(past_event(json!({}), &a, a.end.unwrap_or(now)));
            return;
        };
        let finished = a.end.is_some_and(|e| e <= now);
        if !finished {
            self.subs.insert(
                id,
                Sub::History(HistoryStream {
                    entities: a.entity_ids.iter().cloned().collect(),
                    no_attributes: a.no_attributes,
                    significant: a.significant_only || a.minimal,
                    end: a.end,
                    ready: false,
                    queued: Vec::new(),
                }),
            );
        }
        let (app, tx) = (self.app.clone(), self.tasks.clone());
        tokio::task::spawn_blocking(move || {
            let mut q = a.clone();
            q.end = Some(a.end.unwrap_or(now).min(now + 1));
            let states = crate::history::history_json(&app, &h, &q);
            let msg = past_event(states, &a, q.end.unwrap_or(now));
            let _ = tx.send(if finished {
                Done::Send(vec![msg])
            } else {
                Done::StreamPast { sub: id, msg }
            });
        });
    }

    fn on_data_change(&mut self, (scope, changed_key): &DataChange) {
        let mine = scope.is_none() || scope.as_deref() == Some(self.user.id.as_str());
        if !mine {
            return;
        }
        for (id, sub) in &self.subs {
            if let Sub::Data { user, key } = sub
                && user == scope
                && key == changed_key
            {
                let value = self.app.data.get(user.as_deref(), Some(key));
                self.outbox.push(event(*id, json!({ "value": value })));
            }
        }
    }

    fn on_text(&mut self, text: &str) {
        let msg = match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(m)) => m,
            _ => {
                tracing::debug!("ignoring a malformed WebSocket message");
                return;
            }
        };
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            self.outbox
                .push(error(0, "invalid_format", "Message incorrectly formatted."));
            return;
        };
        let kind = msg.get("type").and_then(Value::as_str).unwrap_or_default();
        self.command(id, kind, &msg);
    }

    fn command(&mut self, id: u64, kind: &str, msg: &Map<String, Value>) {
        if kind == "history/stream" {
            self.history_stream(id, msg);
            return;
        }
        if let Some(answer) = crate::history::command(&self.app, kind, msg) {
            let reply = move |r: crate::history::Reply| match r {
                Ok(v) => result(id, v),
                Err((code, m)) => error(id, code, &m),
            };
            match answer {
                crate::history::Answer::Now(r) => self.outbox.push(reply(r)),
                crate::history::Answer::Blocking(f) => {
                    let tx = self.tasks.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = tx.send(Done::Send(vec![reply(f())]));
                    });
                }
            }
            return;
        }
        let app = &self.app;
        let str_field = |k: &str| msg.get(k).and_then(Value::as_str).map(str::to_string);
        if let Some(r) = crate::registries::command(&app.hass, kind, msg, self.user.is_admin) {
            self.outbox.push(match r {
                Ok(v) => result(id, v),
                Err((code, m)) => error(id, code, &m),
            });
            return;
        }
        let reply = match kind {
            "supported_features" => {
                self.coalesce = msg
                    .get("features")
                    .and_then(|f| f.get("coalesce_messages"))
                    .is_some_and(|v| v.as_u64() == Some(1) || v == true);
                result(id, Value::Null)
            }
            "ping" => json!({"id": id, "type": "pong"}),
            "get_states" => result(
                id,
                Value::Array(
                    app.hass
                        .states()
                        .all()
                        .iter()
                        .map(|s| s.to_json())
                        .collect(),
                ),
            ),
            "get_config" => result(id, app.config_json()),
            "get_services" => result(id, app.hass.services().describe()),
            "get_panels" => result(
                id,
                frontend::panels(
                    app.history.is_some(),
                    app.hass.is_loaded("rules"),
                    has_heat_pump(app),
                ),
            ),
            "auth/current_user" => result(id, self.user.to_json()),

            "subscribe_events" => {
                self.subs.insert(id, Sub::Events(str_field("event_type")));
                result(id, Value::Null)
            }
            "unsubscribe_events" | "unsubscribe" => {
                let sub = msg.get("subscription").and_then(Value::as_u64);
                match sub.and_then(|s| self.subs.remove(&s)) {
                    Some(_) => result(id, Value::Null),
                    None => error(id, "not_found", "Subscription not found."),
                }
            }
            "subscribe_entities" => {
                let filter: Option<HashSet<String>> =
                    msg.get("entity_ids").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    });
                let mut all = Map::new();
                for s in app.hass.states().all() {
                    if filter
                        .as_ref()
                        .is_none_or(|f| f.contains(s.entity_id.as_str()))
                    {
                        all.insert(s.entity_id.to_string(), s.to_compressed());
                    }
                }
                self.subs.insert(id, Sub::Entities(filter));
                self.outbox.push(result(id, Value::Null));
                event(id, single("a", Value::Object(all)))
            }

            "call_service" => {
                self.call_service(id, msg);
                return;
            }
            "config/auth_provider/homeassistant/change_password" => {
                let (current, new) = (
                    str_field("current_password").unwrap_or_default(),
                    str_field("new_password").unwrap_or_default(),
                );
                let (auth, user_id, tx) =
                    (app.auth.clone(), self.user.id.clone(), self.tasks.clone());
                tokio::spawn(async move {
                    let reply = match auth.change_password(&user_id, &current, &new).await {
                        Ok(()) => result(id, Value::Null),
                        Err(_) => error(id, "invalid_current_password", "Invalid current password"),
                    };
                    let _ = tx.send(Done::Send(vec![reply]));
                });
                return;
            }
            "fire_event" => {
                let Some(event_type) = str_field("event_type") else {
                    self.outbox
                        .push(error(id, "invalid_format", "event_type is required"));
                    return;
                };
                let data = match msg.get("event_data") {
                    Some(Value::Object(m)) => m.clone(),
                    _ => Map::new(),
                };
                let ctx = Context::new(Some(self.user.id.clone()));
                let mut ev = Event::new(&event_type, data, ctx.clone());
                ev.origin = enbygg_core::bus::Origin::Remote;
                app.hass.bus().fire(ev);
                result(id, json!({ "context": ctx.to_json() }))
            }
            // Registries without content yet.
            "config/floor_registry/list"
            | "config/label_registry/list"
            | "config/category_registry/list"
            | "config_entries/get"
            | "lovelace/resources"
            | "lovelace/dashboards/list"
            | "manifest/list" => result(id, json!([])),

            // Frontend data.
            "frontend/get_themes" => result(id, crate::brand::themes()),
            "frontend/get_translations" => result(id, json!({ "resources": {} })),
            "frontend/get_icons" => {
                let components = app.hass.components();
                let category = str_field("category").unwrap_or_default();
                let integration = str_field("integration");
                result(
                    id,
                    crate::icons::get_icons(
                        &category,
                        integration.as_deref(),
                        components.iter().map(String::as_str),
                    ),
                )
            }
            "frontend/get_user_data" | "frontend/get_system_data" => {
                let user = (kind == "frontend/get_user_data").then(|| self.user.id.clone());
                let value = app.data.get(user.as_deref(), str_field("key").as_deref());
                result(id, json!({ "value": value }))
            }
            "frontend/set_user_data" | "frontend/set_system_data" => {
                let user = (kind == "frontend/set_user_data").then(|| self.user.id.clone());
                if user.is_none() && !self.user.is_admin {
                    self.outbox.push(error(id, "unauthorized", "Unauthorized"));
                    return;
                }
                let (Some(key), Some(value)) = (str_field("key"), msg.get("value").cloned()) else {
                    self.outbox
                        .push(error(id, "invalid_format", "key and value are required"));
                    return;
                };
                match app.data.set(user.as_deref(), &key, value) {
                    Ok(()) => result(id, Value::Null),
                    Err(e) => error(id, "unknown_error", &e.to_string()),
                }
            }
            "frontend/subscribe_user_data" | "frontend/subscribe_system_data" => {
                let user = (kind == "frontend/subscribe_user_data").then(|| self.user.id.clone());
                let key = str_field("key").unwrap_or_default();
                let value = app.data.get(user.as_deref(), Some(&key));
                self.subs.insert(id, Sub::Data { user, key });
                self.outbox.push(event(id, json!({ "value": value })));
                result(id, Value::Null)
            }

            // Lovelace (default dashboard, storage mode).
            "lovelace/info" => result(id, json!({"resource_mode": "storage"})),
            "lovelace/config" => match app.lovelace.config() {
                Some(c) => result(id, c),
                None => error(id, "config_not_found", "No config found."),
            },
            "lovelace/config/save" => {
                let config = msg.get("config").cloned().unwrap_or(Value::Null);
                match app.lovelace.save(config) {
                    Ok(()) => {
                        app.hass.bus().fire_json(
                            "lovelace_updated",
                            json!({"url_path": null, "mode": "storage"}),
                            Context::new(Some(self.user.id.clone())),
                        );
                        result(id, Value::Null)
                    }
                    Err(e) => error(id, "unknown_error", &e.to_string()),
                }
            }
            "lovelace/config/delete" => match app.lovelace.delete() {
                Ok(()) => result(id, Value::Null),
                Err(e) => error(id, "unknown_error", &e.to_string()),
            },

            // Features enbygg does not have yet, answered the way HA answers when empty.
            "repairs/list_issues" => result(id, json!({ "issues": [] })),
            "http/config" => result(id, json!({})),
            "homeassistant/expose_entity/list" => result(id, json!({ "exposed_entities": {} })),
            "brands/access_token" => {
                result(id, json!({ "token": enbygg_core::ids::random_hex(16) }))
            }
            "usage_prediction/common_control" => result(id, json!({ "entities": [] })),
            "persistent_notification/subscribe" => {
                self.subs.insert(id, Sub::Passive);
                self.outbox.push(result(id, Value::Null));
                event(id, json!({"type": "current", "notifications": {}}))
            }
            "labs/subscribe" => {
                self.subs.insert(id, Sub::Passive);
                self.outbox.push(result(id, Value::Null));
                event(
                    id,
                    json!({
                        "preview_feature": msg.get("preview_feature").cloned().unwrap_or(Value::Null),
                        "domain": msg.get("domain").cloned().unwrap_or(Value::Null),
                        "enabled": false, "is_built_in": true,
                        "feedback_url": "", "learn_more_url": "", "report_issue_url": "",
                    }),
                )
            }
            "config_entries/subscribe" | "config_entries/flow/subscribe" => {
                self.subs.insert(id, Sub::Passive);
                self.outbox.push(event(id, json!([])));
                result(id, Value::Null)
            }

            _ => error(id, "unknown_command", "Unknown command."),
        };
        self.outbox.push(reply);
    }

    /// Run a service call in its own task; its result comes back through `self.tasks`.
    fn call_service(&mut self, id: u64, msg: &Map<String, Value>) {
        let get = |k: &str| {
            msg.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let (domain, service) = (get("domain"), get("service"));
        let mut data = match msg.get("service_data") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        if let Some(target) = msg.get("target") {
            merge_target(&mut data, target);
        }
        let return_response = msg
            .get("return_response")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if crate::admin_only(&domain, &service) && !self.user.is_admin {
            let reply = error(id, "unauthorized", "only an administrator can change rules");
            let _ = self.tasks.send(Done::Send(vec![reply]));
            return;
        }
        let ctx = Context::new(Some(self.user.id.clone()));
        let hass = self.app.hass.clone();
        let tx = self.tasks.clone();
        tokio::spawn(async move {
            let reply = match hass
                .call_service(&domain, &service, data, ctx.clone(), return_response)
                .await
            {
                Ok(response) => {
                    let mut r = json!({ "context": ctx.to_json() });
                    if return_response {
                        r["response"] = response.unwrap_or(Value::Null);
                    }
                    result(id, r)
                }
                Err(e) => error(id, e.ws_code(), &e.to_string()),
            };
            let _ = tx.send(Done::Send(vec![reply]));
        });
    }
}

/// A `subscribe_entities` event for a `state_changed` event: `a` (added), `c` (changed, as a
/// diff) or `r` (removed).
fn entities_event(ev: &Event, filter: Option<&HashSet<String>>) -> Option<Value> {
    let EventData::StateChanged {
        entity_id,
        old_state,
        new_state,
    } = &ev.data
    else {
        return None;
    };
    if filter.is_some_and(|f| !f.contains(entity_id.as_str())) {
        return None;
    }
    Some(entity_change(
        entity_id,
        old_state.as_deref(),
        new_state.as_deref(),
    ))
}

fn entity_change(
    entity_id: &EntityId,
    old: Option<&EntityState>,
    new: Option<&EntityState>,
) -> Value {
    let id = entity_id.to_string();
    match (old, new) {
        (_, None) => json!({ "r": [id] }),
        (None, Some(n)) => single("a", single(&id, n.to_compressed())),
        (Some(o), Some(n)) => single("c", single(&id, EntityState::diff_compressed(o, n))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use enbygg_core::{CoreConfig, Hass};

    #[tokio::test]
    async fn entity_stream_shapes() {
        let hass = Hass::new(CoreConfig::default());
        let mut rx = hass.bus().subscribe();
        let id = EntityId::parse("light.a").unwrap();
        let ctx = Context::default();
        hass.states()
            .set(id.clone(), "off", Map::new(), false, ctx.clone())
            .unwrap();
        hass.states()
            .set(id.clone(), "on", Map::new(), false, ctx.clone())
            .unwrap();
        hass.states().remove("light.a", ctx);

        let added = entities_event(&rx.recv().await.unwrap(), None).unwrap();
        assert_eq!(added["a"]["light.a"]["s"], "off");
        let changed = entities_event(&rx.recv().await.unwrap(), None).unwrap();
        assert_eq!(changed["c"]["light.a"]["+"]["s"], "on");
        let removed = entities_event(&rx.recv().await.unwrap(), None).unwrap();
        assert_eq!(removed, json!({"r": ["light.a"]}));

        let only_b: HashSet<String> = ["light.b".to_string()].into();
        hass.states()
            .set(id, "on", Map::new(), false, Context::default())
            .unwrap();
        assert!(entities_event(&rx.recv().await.unwrap(), Some(&only_b)).is_none());
    }
}

/// A heat pump to draw: someone chose its sensors on the page, or a sensor reads a ground-loop
/// temperature (brine, collector, köldbärare; NIBE's BT10/BT11).
fn has_heat_pump(app: &AppState) -> bool {
    if !app.data.get(None, Some("enbygg_heatpump")).is_null() {
        return true;
    }
    app.hass
        .states()
        .entity_ids(Some("sensor"))
        .iter()
        .any(|id| ground_loop(id.object_id()))
}

fn ground_loop(object_id: &str) -> bool {
    let words: Vec<&str> = object_id.split('_').collect();
    let loop_word = words.iter().any(|w| {
        matches!(
            *w,
            "brine" | "collector" | "kollektor" | "koldbarare" | "sole"
        )
    });
    let direction = words.iter().any(|w| {
        matches!(
            *w,
            "in" | "out" | "inlet" | "outlet" | "ut" | "return" | "retur" | "supply"
        )
    });
    (loop_word && direction) || words.iter().any(|w| *w == "bt10" || *w == "bt11")
}

#[cfg(test)]
mod heat_pump_tests {
    #[test]
    fn ground_loop_sensors_in_several_namings() {
        for id in [
            "thermia_brine_in_temperature",
            "nibe_s1255_bt10_brine_in",
            "collector_out",
            "vp_koldbarare_ut",
            "brine_return_temp",
        ] {
            assert!(super::ground_loop(id), "{id}");
        }
        for id in ["brine_pump_speed", "outdoor_temperature", "inbox_count"] {
            assert!(!super::ground_loop(id), "{id}");
        }
    }
}
