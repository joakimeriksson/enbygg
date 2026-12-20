//! Serving the official HA frontend from a `hass_frontend` directory (the
//! `home-assistant-frontend` package matching the pinned HA version).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use serde_json::{Value, json};
use tower_http::services::{ServeDir, ServeFile};

use crate::AppState;

/// The browser's theme colour: enbygg rust.
const THEME_COLOR: &str = crate::brand::RUST;

/// First path segments that load the app (`index.html`): the frontend's built-in panels and
/// the ones enbygg's components register (see [`panels`]).
const PANEL_PATHS: &[&str] = &[
    "lovelace",
    "config",
    "profile",
    "light",
    "security",
    "climate",
    "home",
    "maintenance",
    "history",
    "energy",
    "graphs",
    "plc",
    "heatpump",
    "notfound",
    "_my_redirect",
];

pub struct Frontend {
    root: PathBuf,
    index_html: String,
    authorize_html: String,
    /// The frontend chunk with enbygg's sidebar title: (file name, contents).
    sidebar_chunk: Option<(String, String)>,
}

impl Frontend {
    pub fn load(root: &Path) -> std::io::Result<Self> {
        let template = std::fs::read_to_string(root.join("index.html"))?;
        let authorize = std::fs::read_to_string(root.join("authorize.html"))?;
        Ok(Self {
            root: root.to_path_buf(),
            index_html: crate::brand::rebrand_html(&render_index(&template), false),
            authorize_html: crate::brand::rebrand_html(&authorize, true),
            sidebar_chunk: crate::brand::patch_sidebar(&root.join("frontend_latest")),
        })
    }
}

/// Fill in `index.html` as HA does: `theme_color`, and no extra modules. The file has two
/// `{% for %}` loops over the (empty) module lists and one value, so no template engine.
fn render_index(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    let mut rest = page;
    while let Some(start) = rest.find("{%") {
        let Some(end) = rest[start..]
            .find("endfor")
            .and_then(|e| rest[start + e..].find("%}").map(|c| start + e + c + 2))
        else {
            break;
        };
        // `{%-`/`-%}` trim the whitespace around the loop.
        out.push_str(rest[..start].trim_end());
        rest = rest[end..].trim_start();
    }
    out.push_str(rest);
    out.replace("{{ theme_color }}", THEME_COLOR)
}

/// Routes for the frontend's files and pages. Without a frontend directory, `/` says how to
/// get one.
pub fn routes(frontend: Option<Arc<Frontend>>) -> Router<AppState> {
    let Some(fe) = frontend else {
        return Router::new().route("/", get(no_frontend));
    };
    let root = fe.root.clone();
    let file = |name: &str| {
        ServeFile::new(root.join(name))
            .precompressed_br()
            .precompressed_gzip()
    };
    let dir = |name: &str| {
        ServeDir::new(root.join(name))
            .precompressed_br()
            .precompressed_gzip()
    };
    let authorize = fe.authorize_html.clone();
    let mut router = crate::brand::routes()
        .route(
            "/auth/authorize",
            get(move || {
                let html = authorize.clone();
                async move { Html(html) }
            }),
        )
        .route_service("/onboarding.html", file("onboarding.html"))
        .nest_service("/static", dir("static"))
        .nest_service("/frontend_latest", dir("frontend_latest"))
        .nest_service("/frontend_es5", dir("frontend_es5"))
        .route("/manifest.json", get(manifest))
        .route("/", get(index))
        .route(
            "/developer-tools",
            get(|| async { Redirect::permanent("/config/developer-tools") }),
        )
        .route(
            "/.well-known/change-password",
            get(|| async { Redirect::to("/profile") }),
        );
    if let Some((name, js)) = fe.sidebar_chunk.clone() {
        let js = axum::body::Bytes::from(js);
        router = router.route(
            &format!("/frontend_latest/{name}"),
            get(move || {
                let js = js.clone();
                async move {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        js,
                    )
                }
            }),
        );
    }
    for name in [
        "service_worker.js",
        "sw-modern.js",
        "sw-modern.js.map",
        "sw-legacy.js",
        "sw-legacy.js.map",
        "robots.txt",
    ] {
        router = router.route_service(&format!("/{name}"), file(name));
    }
    router.fallback(panel)
}

async fn no_frontend() -> Html<&'static str> {
    Html(
        "<!DOCTYPE html><title>enbygg</title><h1>enbygg is running</h1>\
         <p>The HA frontend is not installed. Run <code>scripts/fetch-frontend.sh</code> and \
         start enbygg with <code>--frontend .cache/frontend/hass_frontend</code>.</p>\
         <p>The API is at <code>/api/</code> and <code>/api/websocket</code>.</p>",
    )
}

async fn index(State(app): State<AppState>) -> Response {
    match &app.frontend {
        Some(fe) => Html(fe.index_html.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `/{panel}/...` loads the app for known panels; everything else is a 404.
async fn panel(State(app): State<AppState>, req: Request) -> Response {
    let first = req
        .uri()
        .path()
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or_default();
    match &app.frontend {
        Some(fe) if *req.method() == axum::http::Method::GET && PANEL_PATHS.contains(&first) => {
            Html(fe.index_html.clone()).into_response()
        }
        _ => (StatusCode::NOT_FOUND, "404: Not Found").into_response(),
    }
}

async fn manifest() -> Response {
    let icons: Vec<Value> = [192, 384, 512, 1024]
        .iter()
        .map(|s| {
            json!({"src": format!("/static/icons/favicon-{s}x{s}.png"), "sizes": format!("{s}x{s}"),
                   "type": "image/png", "purpose": "any"})
        })
        .collect();
    let body = json!({
        "background_color": "#FFFFFF",
        "description": "enbygg: a small, fast home automation core.",
        "dir": "ltr",
        "display": "standalone",
        "icons": icons,
        "id": "/?homescreen=1",
        "lang": "en-US",
        "name": "enbygg",
        "short_name": "enbygg",
        "start_url": "/?homescreen=1",
        "theme_color": THEME_COLOR,
    });
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        body.to_string(),
    )
        .into_response()
}

fn panel_json(
    name: &str,
    icon: Option<&str>,
    title: Option<&str>,
    admin: bool,
    sidebar: bool,
) -> Value {
    json!({
        "component_name": name,
        "icon": icon,
        "title": title,
        "default_visible": true,
        "config": null,
        "url_path": name,
        "require_admin": admin,
        "config_panel_domain": null,
        "show_in_sidebar": sidebar,
    })
}

/// `get_panels`: the panels enbygg backs. History adds HA's history and energy panels, and
/// enbygg's own graphs; a heat pump among the sensors adds its schematic.
pub fn panels(history: bool, rules: bool, heat_pump: bool) -> Value {
    let mut list = vec![
        panel_json("lovelace", None, None, false, true),
        panel_json("config", Some("mdi:cog"), Some("config"), true, true),
        panel_json("profile", None, None, false, true),
        panel_json("notfound", None, None, false, true),
        panel_json("_my_redirect", None, None, false, true),
        panel_json("light", Some("mdi:lamps"), Some("light"), false, false),
        panel_json(
            "security",
            Some("mdi:security"),
            Some("security"),
            false,
            false,
        ),
        panel_json(
            "climate",
            Some("mdi:home-thermometer"),
            Some("climate"),
            false,
            false,
        ),
        panel_json("home", Some("mdi:home"), Some("home"), false, false),
        panel_json(
            "maintenance",
            Some("mdi:wrench"),
            Some("maintenance"),
            false,
            false,
        ),
    ];
    if history {
        list.push(panel_json(
            "history",
            Some("mdi:chart-box"),
            Some("history"),
            false,
            true,
        ));
        list.push(panel_json(
            "energy",
            Some("mdi:lightning-bolt"),
            Some("energy"),
            false,
            true,
        ));
        let mut graphs = panel_json(
            "iframe",
            Some("mdi:chart-areaspline"),
            Some("Graphs"),
            false,
            true,
        );
        graphs["url_path"] = "graphs".into();
        graphs["config"] = json!({"url": "/enbygg/history"});
        list.push(graphs);
    }
    if rules {
        let mut plc = panel_json("iframe", Some("mdi:state-machine"), Some("PLC"), true, true);
        plc["url_path"] = "plc".into();
        plc["config"] = json!({"url": "/enbygg/plc"});
        list.push(plc);
    }
    if heat_pump {
        let mut hp = panel_json(
            "iframe",
            Some("mdi:heat-pump"),
            Some("Heat pump"),
            false,
            true,
        );
        hp["url_path"] = "heatpump".into();
        hp["config"] = json!({"url": "/enbygg/heatpump"});
        list.push(hp);
    }
    let mut m = serde_json::Map::new();
    for p in list {
        if let Some(name) = p["url_path"].as_str() {
            m.insert(name.to_string(), p.clone());
        }
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_ha_index_template() {
        let t = concat!(
            r#"<meta name="theme-color" content="{{ theme_color }}"><script>"#,
            "{%- for extra_module in extra_modules -%}\n",
            "        import(\"{{ extra_module }}\");\n",
            "{%- endfor -%}\n",
            "</script>",
        );
        assert_eq!(
            render_index(t),
            r##"<meta name="theme-color" content="#B7410E"><script></script>"##
        );
    }

    #[test]
    fn panel_list() {
        let p = panels(true, true, false);
        assert_eq!(p["plc"]["config"]["url"], "/enbygg/plc");
        assert_eq!(p["plc"]["require_admin"], true);
        assert!(panels(true, false, false).get("plc").is_none());
        assert_eq!(p["graphs"]["config"]["url"], "/enbygg/history");
        assert!(panels(false, false, false).get("history").is_none());
        assert!(p.get("heatpump").is_none());
        assert_eq!(
            panels(false, false, true)["heatpump"]["config"]["url"],
            "/enbygg/heatpump"
        );
        assert_eq!(p["config"]["require_admin"], true);
        assert_eq!(p["lovelace"]["show_in_sidebar"], true);
    }
}
