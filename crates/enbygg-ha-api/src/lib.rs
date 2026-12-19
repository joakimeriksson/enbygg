//! Home Assistant's WebSocket and REST APIs on top of the enbygg kernel, so the official HA
//! frontend and Companion apps work unchanged (docs/design.md §5).

pub mod auth;
pub mod brand;
pub mod data;
pub mod form;
pub mod frontend;
pub mod history;
pub mod http;
pub mod icons;
pub mod registries;
pub mod storage;
pub mod ws;

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use enbygg_core::Hass;
use serde_json::{Value, json};

use crate::auth::Auth;
use crate::data::{FrontendData, Lovelace};
use crate::frontend::Frontend;
use crate::storage::Store;

/// The HA version enbygg is wire-compatible with. The frontend gates features on it.
pub const HA_VERSION: &str = "2026.11.2";
/// The `home-assistant-frontend` release bundled with [`HA_VERSION`].
pub const FRONTEND_VERSION: &str = "20261028.6";

/// Components the API layer provides, reported in `get_config`.
const API_COMPONENTS: &[&str] = &[
    "api",
    "auth",
    "config",
    "frontend",
    "system_log",
    "http",
    "lovelace",
    "onboarding",
    "websocket_api",
];

#[derive(Clone)]
pub struct AppState {
    pub hass: Hass,
    pub auth: Arc<Auth>,
    pub frontend: Option<Arc<Frontend>>,
    pub data: Arc<FrontendData>,
    pub lovelace: Arc<Lovelace>,
    pub config_dir: PathBuf,
    /// The recorder, when history is on.
    pub history: Option<Arc<enbygg_history::History>>,
    pub energy: Arc<history::Energy>,
}

/// Services only admins may call: the PLC manager reads and changes rule files and the
/// running programs.
pub fn admin_only(domain: &str, service: &str) -> bool {
    domain == "rules" && service != "monitor" && service != "reload"
}

/// `system_log.write`: the frontend reports its own errors here. enbygg logs them.
fn register_system_log(hass: &Hass) {
    hass.register_service(
        "system_log",
        "write",
        serde_json::json!({"name": "Write", "description": "Write a log entry.", "fields": {}}),
        enbygg_core::service::SupportsResponse::None,
        enbygg_core::service::handler(|call| async move {
            let text = |k: &str| {
                call.data
                    .get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let message = match call.data.get("message") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => String::new(),
            };
            let logger = text("logger");
            match text("level").as_str() {
                "debug" | "info" => tracing::info!(target: "system_log", "{logger}: {message}"),
                "warning" => tracing::warn!(target: "system_log", "{logger}: {message}"),
                _ => tracing::error!(target: "system_log", "{logger}: {message}"),
            }
            Ok(None)
        }),
    );
}

impl AppState {
    pub fn new(hass: Hass, auth: Arc<Auth>, config_dir: &Path, frontend: Option<Frontend>) -> Self {
        for c in API_COMPONENTS {
            hass.mark_loaded(c);
        }
        register_system_log(&hass);
        let store = Store::new(config_dir);
        Self {
            hass,
            auth,
            frontend: frontend.map(Arc::new),
            data: Arc::new(FrontendData::new(store.clone())),
            lovelace: Arc::new(Lovelace::load(store.clone())),
            config_dir: config_dir.to_path_buf(),
            history: None,
            energy: Arc::new(history::Energy::load(store)),
        }
    }

    /// Answer history, statistics and the Energy dashboard from this recorder.
    pub fn with_history(mut self, h: Option<Arc<enbygg_history::History>>) -> Self {
        if h.is_some() {
            for c in ["recorder", "history", "logbook", "energy"] {
                self.hass.mark_loaded(c);
            }
        }
        self.history = h;
        self
    }

    /// `get_config` and `/api/config`.
    pub fn config_json(&self) -> Value {
        let c = self.hass.config();
        let www = self.config_dir.join("www").display().to_string();
        json!({
            "allowlist_external_dirs": [www],
            "allowlist_external_urls": [],
            "components": self.hass.components(),
            "config_dir": self.config_dir.display().to_string(),
            "config_source": "storage",
            "country": c.country,
            "currency": c.currency,
            "debug": false,
            "elevation": c.elevation,
            "external_url": c.external_url,
            "internal_url": c.internal_url,
            "language": c.language,
            "latitude": c.latitude,
            "location_name": c.location_name,
            "logging": {"log_file_disabled_reason": null},
            "longitude": c.longitude,
            "radius": c.radius,
            "recovery_mode": false,
            "safe_mode": false,
            "state": "RUNNING",
            "time_zone": c.time_zone,
            "unit_system": c.unit_system.to_json(),
            "version": HA_VERSION,
            "whitelist_external_dirs": [www],
        })
    }
}

pub fn router(state: AppState) -> Router {
    let fe = state.frontend.clone();
    http::routes().merge(frontend::routes(fe)).with_state(state)
}

/// Serve until `shutdown` resolves.
pub async fn serve(
    state: AppState,
    addr: SocketAddr,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("listening on http://{addr}");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}
