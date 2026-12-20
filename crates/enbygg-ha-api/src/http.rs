//! REST API (`/api/...`) and the auth endpoints (`/auth/...`).

use std::collections::HashMap;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use enbygg_core::bus::EventData;
use enbygg_core::{Context, EntityId, ServiceData};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::auth::{AuthError, User};
use crate::{history, ws};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/", get(api_root))
        .route("/api/config", get(api_config))
        .route("/api/states", get(api_states))
        .route(
            "/api/states/{entity_id}",
            get(api_state).post(api_set_state).delete(api_delete_state),
        )
        .route("/api/services", get(api_services))
        .route("/api/services/{domain}/{service}", post(api_call_service))
        .route("/api/events/{event_type}", post(api_fire_event))
        .route("/api/onboarding", get(onboarding))
        .route("/api/websocket", get(ws::handler))
        .route("/api/history/period", get(history::api_history_period))
        .route(
            "/api/history/period/{start}",
            get(history::api_history_period),
        )
        .route("/api/enbygg/history/graph", get(history::api_graph))
        .route("/api/enbygg/history/entities", get(history::api_entities))
        .route("/api/enbygg/history/export.csv", get(history::api_export))
        .route("/enbygg/history", get(history::page))
        .route("/enbygg/plc", get(plc_page))
        .route("/enbygg/heatpump", get(heatpump_page))
        .route("/auth/providers", get(providers))
        .route("/auth/login_flow", post(login_flow_start))
        .route(
            "/auth/login_flow/{flow_id}",
            post(login_flow_step).delete(login_flow_delete),
        )
        .route("/auth/token", post(token))
        .route("/auth/revoke", post(revoke))
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_metadata),
        )
}

/// `/enbygg/plc`: the PLC manager. Like the graph page it signs in with the HA frontend's
/// tokens; everything it does goes through the `rules.*` services.
async fn plc_page() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("plc.html"),
    )
        .into_response()
}

/// `/enbygg/heatpump`: a live schematic of a heat pump, drawn from its sensors. Signs in with the
/// HA frontend's tokens and only reads `/api/states`.
async fn heatpump_page() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("heatpump.html"),
    )
        .into_response()
}

/// A request with a valid `Authorization: Bearer` access token.
pub struct Authed(pub User);

impl FromRequestParts<AppState> for Authed {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(|t| state.auth.validate(t.trim()))
            .map(Authed)
            .ok_or_else(|| (StatusCode::UNAUTHORIZED, "401: Unauthorized").into_response())
    }
}

fn message(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "message": msg }))).into_response()
}

/// Parse an optional JSON object body (an empty body is `{}`).
fn json_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(message(
            StatusCode::BAD_REQUEST,
            "Data should be a JSON object.",
        )),
        Err(_) => Err(message(
            StatusCode::BAD_REQUEST,
            "Data should be valid JSON.",
        )),
    }
}

async fn api_root(_: Authed) -> Json<Value> {
    Json(json!({"message": "API running."}))
}

async fn api_config(_: Authed, State(app): State<AppState>) -> Json<Value> {
    Json(app.config_json())
}

async fn api_states(_: Authed, State(app): State<AppState>) -> Json<Value> {
    Json(Value::Array(
        app.hass
            .states()
            .all()
            .iter()
            .map(|s| s.to_json())
            .collect(),
    ))
}

async fn api_state(
    _: Authed,
    State(app): State<AppState>,
    Path(entity_id): Path<String>,
) -> Response {
    match app.hass.states().get(&entity_id) {
        Some(s) => Json(s.to_json()).into_response(),
        None => message(StatusCode::NOT_FOUND, "Entity not found."),
    }
}

async fn api_set_state(
    Authed(user): Authed,
    State(app): State<AppState>,
    Path(entity_id): Path<String>,
    body: Bytes,
) -> Response {
    let Ok(id) = EntityId::parse(&entity_id) else {
        return message(StatusCode::BAD_REQUEST, "Invalid entity ID specified.");
    };
    let data = match json_object(&body) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let Some(state) = data.get("state").and_then(Value::as_str) else {
        return message(StatusCode::BAD_REQUEST, "No state specified.");
    };
    let attributes = match data.get("attributes") {
        Some(Value::Object(a)) => a.clone(),
        _ => Map::new(),
    };
    let force = data
        .get("force_update")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let existed = app.hass.states().get(&entity_id).is_some();
    let ctx = Context::new(Some(user.id));
    if let Err(e) = app.hass.states().set(id, state, attributes, force, ctx) {
        return message(StatusCode::BAD_REQUEST, &e.to_string());
    }
    let status = if existed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    let body = app
        .hass
        .states()
        .get(&entity_id)
        .map(|s| s.to_json())
        .unwrap_or(Value::Null);
    (
        status,
        [(header::LOCATION, format!("/api/states/{entity_id}"))],
        Json(body),
    )
        .into_response()
}

async fn api_delete_state(
    Authed(user): Authed,
    State(app): State<AppState>,
    Path(entity_id): Path<String>,
) -> Response {
    if app
        .hass
        .states()
        .remove(&entity_id, Context::new(Some(user.id)))
    {
        message(StatusCode::OK, "Entity removed.")
    } else {
        message(StatusCode::NOT_FOUND, "Entity not found.")
    }
}

async fn api_services(_: Authed, State(app): State<AppState>) -> Json<Value> {
    let described = app.hass.services().describe();
    let list = described
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(d, s)| json!({"domain": d, "services": s}))
                .collect()
        })
        .unwrap_or_default();
    Json(Value::Array(list))
}

/// Call a service; respond with the states that changed during the call (HA's behaviour), and
/// the service's response when `?return_response` is given.
async fn api_call_service(
    Authed(user): Authed,
    State(app): State<AppState>,
    Path((domain, service)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let data: ServiceData = match json_object(&body) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if crate::admin_only(&domain, &service) && !user.is_admin {
        return message(
            StatusCode::UNAUTHORIZED,
            "only an administrator can change rules",
        );
    }
    let return_response = query.contains_key("return_response");
    let ctx = Context::new(Some(user.id));
    let mut events = app.hass.bus().subscribe();
    let result = app
        .hass
        .call_service(&domain, &service, data, ctx.clone(), return_response)
        .await;
    let mut changed = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let EventData::StateChanged {
            new_state: Some(s), ..
        } = &ev.data
            && ev.context.id == ctx.id
        {
            changed.push(s.to_json());
        }
    }
    match result {
        Ok(response) if return_response => Json(json!({
            "changed_states": changed,
            "service_response": response.unwrap_or(Value::Null),
        }))
        .into_response(),
        Ok(_) => Json(Value::Array(changed)).into_response(),
        Err(e) => message(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

async fn api_fire_event(
    Authed(user): Authed,
    State(app): State<AppState>,
    Path(event_type): Path<String>,
    body: Bytes,
) -> Response {
    let data = match json_object(&body) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let mut event = enbygg_core::Event::new(&event_type, data, Context::new(Some(user.id)));
    event.origin = enbygg_core::bus::Origin::Remote;
    app.hass.bus().fire(event);
    message(StatusCode::OK, &format!("Event {event_type} fired."))
}

/// Onboarding is never pending: the owner account is created on first start.
async fn onboarding() -> Json<Value> {
    Json(json!([
        {"step": "user", "done": true},
        {"step": "core_config", "done": true},
        {"step": "analytics", "done": true},
        {"step": "integration", "done": true},
    ]))
}

// ---- auth -------------------------------------------------------------------------------------

fn form_body(headers: &HeaderMap, body: &Bytes) -> HashMap<String, String> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    crate::form::parse(content_type, body)
}

const HANDLER: [Option<&str>; 2] = [Some("homeassistant"), None];

async fn providers() -> Json<Value> {
    Json(json!({
        "providers": [{"name": "Home Assistant Local", "id": null, "type": "homeassistant"}],
        "preselect_remember_me": true,
    }))
}

fn login_form(flow_id: &str, errors: Value) -> Value {
    json!({
        "type": "form",
        "flow_id": flow_id,
        "handler": HANDLER,
        "data_schema": [
            {"type": "string", "name": "username", "required": true},
            {"type": "string", "name": "password", "required": true},
        ],
        "errors": errors,
        "description_placeholders": null,
        "last_step": null,
        "preview": null,
        "step_id": "init",
    })
}

#[derive(Deserialize)]
struct FlowStart {
    client_id: String,
    #[serde(default)]
    handler: Vec<Option<String>>,
    redirect_uri: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

/// A JSON body whatever its `Content-Type`: the HA frontend's login page posts JSON as
/// `text/plain`, and HA accepts it.
fn lenient_json<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, Response> {
    serde_json::from_slice(body)
        .map_err(|_| message(StatusCode::BAD_REQUEST, "Invalid JSON specified"))
}

async fn login_flow_start(State(app): State<AppState>, body: Bytes) -> Response {
    let req: FlowStart = match lenient_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if req.handler.first().cloned().flatten().as_deref() != Some("homeassistant") {
        return message(StatusCode::NOT_FOUND, "Invalid handler specified");
    }
    if req.code_challenge.is_some() && req.code_challenge_method.as_deref() != Some("S256") {
        return message(StatusCode::BAD_REQUEST, "Invalid code challenge method");
    }
    match app.auth.start_login_flow(
        &req.client_id,
        req.redirect_uri.as_deref(),
        req.code_challenge,
    ) {
        Ok(flow_id) => Json(login_form(&flow_id, json!({}))).into_response(),
        Err(_) => message(StatusCode::BAD_REQUEST, "Invalid redirect URI"),
    }
}

#[derive(Deserialize)]
struct FlowStep {
    client_id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

async fn login_flow_step(
    State(app): State<AppState>,
    Path(flow_id): Path<String>,
    body: Bytes,
) -> Response {
    let req: FlowStep = match lenient_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    match app
        .auth
        .finish_login_flow(&flow_id, &req.username, &req.password, &req.client_id)
        .await
    {
        Ok(code) => Json(json!({
            "type": "create_entry",
            "flow_id": flow_id,
            "handler": HANDLER,
            "description": null,
            "description_placeholders": null,
            "result": code,
        }))
        .into_response(),
        Err(AuthError::InvalidAuth) => {
            Json(login_form(&flow_id, json!({"base": "invalid_auth"}))).into_response()
        }
        Err(_) => message(StatusCode::NOT_FOUND, "Invalid flow specified"),
    }
}

async fn login_flow_delete(Path(_flow_id): Path<String>) -> Response {
    message(StatusCode::OK, "Flow aborted")
}

async fn token(State(app): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let form = form_body(&headers, &body);
    let get = |k: &str| form.get(k).map(String::as_str);
    // Legacy revoke through the token endpoint.
    if get("action") == Some("revoke") {
        if let Some(t) = get("token") {
            app.auth.revoke(t);
        }
        return StatusCode::OK.into_response();
    }
    let client_id = get("client_id").unwrap_or_default();
    let result = match get("grant_type") {
        Some("authorization_code") => match get("code") {
            Some(code) => app
                .auth
                .exchange_code(client_id, code, get("code_verifier")),
            None => Err(AuthError::InvalidRequest("Invalid code")),
        },
        Some("refresh_token") => match get("refresh_token") {
            Some(t) => app.auth.refresh(client_id, t),
            None => Err(AuthError::InvalidRequest("Invalid refresh token")),
        },
        _ => Err(AuthError::InvalidRequest("Unsupported grant type")),
    };
    let no_store = [(header::CACHE_CONTROL, "no-store")];
    match result {
        Ok(tokens) => (no_store, Json(tokens.to_json())).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, no_store, Json(e.oauth_json())).into_response(),
    }
}

async fn revoke(State(app): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let form = form_body(&headers, &body);
    if let Some(t) = form.get("token") {
        app.auth.revoke(t);
    }
    StatusCode::OK.into_response()
}

async fn oauth_metadata(headers: HeaderMap) -> Json<Value> {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost:8123");
    let base = format!("http://{host}");
    Json(json!({
        "authorization_endpoint": format!("{base}/auth/authorize"),
        "token_endpoint": format!("{base}/auth/token"),
        "revocation_endpoint": format!("{base}/auth/revoke"),
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "response_types_supported": ["code"],
        "service_documentation": "https://developers.home-assistant.io/docs/auth_api",
        "issuer": base,
    }))
}
