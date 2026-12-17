//! enbygg's own logo, icons and rust colour theme, served in place of Home Assistant's.
//!
//! The SVGs in `brand/` are the source; `scripts/render-brand.mjs` renders the PNG and ICO
//! sizes the frontend asks for. All files are compiled into the binary.

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::{Map, Value, json};

use crate::AppState;

/// enbygg rust: the brand colour.
pub const RUST: &str = "#B7410E";

/// Name of the default theme in `frontend/get_themes`.
pub const THEME: &str = "enbygg";

/// Files served under `/static/...`: (path, bytes).
const FILES: &[(&str, &[u8])] = &[
    ("icons/favicon.ico", include_bytes!("../brand/favicon.ico")),
    (
        "icons/favicon-16x16.png",
        include_bytes!("../brand/favicon-16x16.png"),
    ),
    (
        "icons/favicon-32x32.png",
        include_bytes!("../brand/favicon-32x32.png"),
    ),
    (
        "icons/favicon-192x192.png",
        include_bytes!("../brand/favicon-192x192.png"),
    ),
    (
        "icons/favicon-384x384.png",
        include_bytes!("../brand/favicon-384x384.png"),
    ),
    (
        "icons/favicon-512x512.png",
        include_bytes!("../brand/favicon-512x512.png"),
    ),
    (
        "icons/favicon-1024x1024.png",
        include_bytes!("../brand/favicon-1024x1024.png"),
    ),
    (
        "icons/favicon-apple-180x180.png",
        include_bytes!("../brand/favicon-apple-180x180.png"),
    ),
    (
        "icons/maskable_icon-48x48.png",
        include_bytes!("../brand/maskable_icon-48x48.png"),
    ),
    (
        "icons/maskable_icon-72x72.png",
        include_bytes!("../brand/maskable_icon-72x72.png"),
    ),
    (
        "icons/maskable_icon-96x96.png",
        include_bytes!("../brand/maskable_icon-96x96.png"),
    ),
    (
        "icons/maskable_icon-128x128.png",
        include_bytes!("../brand/maskable_icon-128x128.png"),
    ),
    (
        "icons/maskable_icon-192x192.png",
        include_bytes!("../brand/maskable_icon-192x192.png"),
    ),
    (
        "icons/maskable_icon-384x384.png",
        include_bytes!("../brand/maskable_icon-384x384.png"),
    ),
    (
        "icons/maskable_icon-512x512.png",
        include_bytes!("../brand/maskable_icon-512x512.png"),
    ),
    (
        "icons/tile-win-70x70.png",
        include_bytes!("../brand/tile-win-70x70.png"),
    ),
    (
        "icons/tile-win-150x150.png",
        include_bytes!("../brand/tile-win-150x150.png"),
    ),
    (
        "icons/tile-win-310x150.png",
        include_bytes!("../brand/tile-win-310x150.png"),
    ),
    (
        "icons/tile-win-310x310.png",
        include_bytes!("../brand/tile-win-310x310.png"),
    ),
    (
        "icons/mask-icon.svg",
        include_bytes!("../brand/mask-icon.svg"),
    ),
    ("icons/enbygg.svg", include_bytes!("../brand/logo.svg")),
    (
        "images/home-assistant-logo-loading.svg",
        include_bytes!("../brand/logo-loading.svg"),
    ),
];

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

/// Routes for the brand files. They take precedence over the frontend's `/static` directory.
pub fn routes() -> Router<AppState> {
    let mut router = Router::new();
    for &(path, bytes) in FILES {
        let ct = content_type(path);
        router = router.route(
            &format!("/static/{path}"),
            get(move || async move {
                (
                    [
                        (header::CONTENT_TYPE, ct),
                        (header::CACHE_CONTROL, "public, max-age=86400"),
                    ],
                    bytes,
                )
                    .into_response()
            }),
        );
    }
    router
}

/// Rewrite one of the frontend's HTML pages to carry enbygg's name and colours. `force`
/// makes the colours win over the page's own styles (the login page has no themes); the app
/// itself leaves them overridable so a user-chosen theme still applies.
pub fn rebrand_html(html: &str, force: bool) -> String {
    let mut out = html
        .replace("<title>Home Assistant</title>", "<title>enbygg</title>")
        .replace("alt=\"Home Assistant\"", "alt=\"enbygg\"");
    // enbygg is not a project of the Open Home Foundation: drop the launch screen attribution.
    if let Some(start) = out.find("<div class=\"ohf-logo\">")
        && let Some(len) = out[start..].find("</picture></div>")
    {
        out.replace_range(start..start + len + "</picture></div>".len(), "");
    }
    // Rust colours before the theme loads (launch screen, login page).
    let important = if force { " !important" } else { "" };
    let mut vars = format!("--primary-color:{RUST}{important};");
    for (step, color) in SCALE {
        vars.push_str(&format!("--ha-color-primary-{step}:{color}{important};"));
    }
    out.replacen(
        "</head>",
        &format!("<style>html:root{{{vars}}}</style></head>"),
        1,
    )
}

/// The text the frontend hard-codes as the sidebar title, and enbygg's replacement.
const SIDEBAR_TITLE: (&str, &str) = (
    "this.sidebarTitle=\"Home Assistant\"",
    "this.sidebarTitle=\"enbygg\"",
);

/// Find the frontend chunk that sets the sidebar title and return its file name and patched
/// contents. Returns `None` if this frontend build does not contain the text.
pub fn patch_sidebar(frontend_latest: &std::path::Path) -> Option<(String, String)> {
    for entry in std::fs::read_dir(frontend_latest).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".js") {
            continue;
        }
        let Ok(js) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if js.contains(SIDEBAR_TITLE.0) {
            return Some((name, js.replacen(SIDEBAR_TITLE.0, SIDEBAR_TITLE.1, 1)));
        }
    }
    None
}

/// The rust colour scale, from darkest (05) to lightest (95).
const SCALE: [(&str, &str); 11] = [
    ("05", "#200a02"),
    ("10", "#3b1405"),
    ("20", "#5d1f07"),
    ("30", "#87300a"),
    ("40", "#b7410e"),
    ("50", "#d6571e"),
    ("60", "#e7733e"),
    ("70", "#f09a6f"),
    ("80", "#f7c3a6"),
    ("90", "#fbe2d3"),
    ("95", "#fdf1e9"),
];

/// Entity icon colours set to rust: the generic active colour and every domain's
/// everyday "on/active" colour. Safety colours (smoke, leaks, open locks, low battery,
/// alarms) keep HA's red/orange/green so they still stand out.
const ACTIVE: &[&str] = &[
    "state-active-color",
    "state-light-active-color",
    "state-switch-active-color",
    "state-binary_sensor-active-color",
    "state-fan-active-color",
    "state-cover-active-color",
    "state-media_player-active-color",
    "state-humidifier-on-color",
    "state-valve-active-color",
    "state-vacuum-active-color",
    "state-lawn_mower-active-color",
    "state-device_tracker-active-color",
    "state-person-active-color",
    "state-update-active-color",
    "state-climate-heat-cool-color",
    "state-climate-auto-color",
    "state-sun-above_horizon-color",
];

fn mode(icon: &str, active: &str) -> Value {
    let mut m = Map::new();
    for (step, color) in SCALE {
        m.insert(format!("ha-color-primary-{step}"), json!(color));
    }
    m.insert("primary-color".into(), json!(RUST));
    m.insert("accent-color".into(), json!("#e7733e"));
    m.insert("state-icon-color".into(), json!(icon));
    for key in ACTIVE {
        m.insert((*key).into(), json!(active));
    }
    Value::Object(m)
}

/// `frontend/get_themes`: the enbygg theme, the default for light and dark mode.
pub fn themes() -> Value {
    json!({
        "themes": {
            THEME: {
                "modes": {
                    "light": mode(RUST, RUST),
                    "dark": mode("#e7733e", "#f09a6f"),
                }
            }
        },
        "default_theme": THEME,
        "default_dark_theme": THEME,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebrands_launch_screen() {
        let html = "<html><head><title>Home Assistant</title></head><body>\
            <img class=\"ha-logo\" alt=\"Home Assistant\">\
            <div class=\"ohf-logo\"><span>A project from the</span><picture><img></picture></div>\
            </body></html>";
        let out = rebrand_html(html, false);
        assert!(out.contains("<title>enbygg</title>"));
        assert!(!out.contains("ohf-logo"));
        assert!(!out.contains("Home Assistant"));
        assert!(out.contains("--primary-color:#B7410E;"));
        assert!(rebrand_html(html, true).contains("--primary-color:#B7410E !important;"));
    }

    #[test]
    fn patches_sidebar_title() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.js"), "x").unwrap();
        std::fs::write(
            dir.path().join("b.js"),
            "constructor(){this.sidebarTitle=\"Home Assistant\",this.y=1}",
        )
        .unwrap();
        let (name, js) = patch_sidebar(dir.path()).unwrap();
        assert_eq!(name, "b.js");
        assert!(js.contains("this.sidebarTitle=\"enbygg\""));
    }

    #[test]
    fn theme_is_default_with_both_modes() {
        let t = themes();
        assert_eq!(t["default_theme"], THEME);
        let light = &t["themes"][THEME]["modes"]["light"];
        assert_eq!(light["state-light-active-color"], RUST);
        assert_eq!(light["ha-color-primary-40"], "#b7410e");
        assert!(t["themes"][THEME]["modes"]["dark"].is_object());
    }

    #[test]
    fn every_brand_file_is_typed() {
        for (path, bytes) in FILES {
            assert!(!bytes.is_empty(), "{path}");
            assert_ne!(content_type(path), "application/octet-stream", "{path}");
        }
    }
}
