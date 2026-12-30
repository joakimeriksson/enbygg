//! enbygg's documentation, built into the server.
//!
//! The Markdown in `docs/` is embedded at build time, so a server always carries the guide for
//! its own version and needs no internet to show it. The same files are the GitHub Pages site.
//! The server serves them at `/docs/…`, and sends the frontend's help links (which point at
//! Home Assistant's site in the upstream frontend) to the matching page here: see [`for_ha`].
//!
//! Pure: no I/O. The server does the HTTP.

use std::fmt::Write as _;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd, html};

mod files {
    include!(concat!(env!("OUT_DIR"), "/files.rs"));
}

/// The guide's table of contents: section, then (title, page) in reading order. Pages are
/// paths under `docs/` without `.md`.
pub const NAV: &[(&str, &[(&str, &str)])] = &[
    (
        "Start here",
        &[
            ("Overview", "guide/index"),
            ("Install and first start", "guide/install"),
            ("Coming from Home Assistant", "guide/coming-from-ha"),
            ("The configuration file", "guide/configuration"),
            ("Rooms, devices and dashboards", "guide/dashboards"),
        ],
    ),
    (
        "Devices",
        &[
            ("Devices and plugins", "guide/plugins/index"),
            ("IKEA DIRIGERA", "guide/plugins/dirigera"),
            ("Philips Hue", "guide/plugins/hue"),
            ("Zigbee2MQTT", "guide/plugins/zigbee2mqtt"),
            ("Z-Wave", "guide/plugins/zwave"),
            ("Shelly", "guide/plugins/shelly"),
            ("MQTT devices", "guide/plugins/mqtt"),
            ("P1 electricity meter", "guide/plugins/p1"),
            ("Modbus", "guide/plugins/modbus"),
            ("Phone notifications (ntfy)", "guide/plugins/ntfy"),
            ("Plugins from others", "guide/plugins/wasm"),
        ],
    ),
    (
        "Automations",
        &[
            ("Automations", "guide/automations"),
            ("Tutorial: rules and PLC programs", "tutorial"),
            ("PLC nodes on ESP32", "plc-nodes"),
        ],
    ),
    (
        "Everyday use",
        &[
            ("History and graphs", "guide/history"),
            ("Energy and the heat pump", "guide/energy"),
            ("The phone app and remote access", "guide/phone-app"),
            ("Users, passwords and tokens", "guide/users"),
            ("Backups and upgrades", "guide/backups"),
            ("When something is wrong", "guide/troubleshooting"),
            ("What enbygg leaves out", "guide/not-in-enbygg"),
            ("Getting help", "guide/help"),
        ],
    ),
    (
        "For developers",
        &[
            ("Architecture", "architecture"),
            ("Design", "design"),
            ("Writing a plugin", "writing-plugins"),
        ],
    ),
];

/// Where the source of the docs lives, for "edit this page".
const REPO: &str = "https://github.com/joakimeriksson/enbygg/blob/main";
const SOURCE: &str = "https://github.com/joakimeriksson/enbygg/blob/main/docs";

/// Where a link in the page `key` leads when the page is served at `/docs/{key}`. Links are
/// written as on GitHub (`../tutorial.md#timers`): a page loses its `.md`, a folder's
/// `index.md` becomes the folder, and a file outside `docs/` (the code, the README) is linked
/// on GitHub. Absolute links and other sites are left as they are.
pub fn link(key: &str, dest: &str) -> String {
    if dest.contains("://")
        || dest.starts_with('/')
        || dest.starts_with('#')
        || dest.starts_with("mailto:")
    {
        return dest.to_string();
    }
    let (path, anchor) = match dest.split_once('#') {
        Some((p, a)) => (p, format!("#{a}")),
        None => (dest, String::new()),
    };
    let mut parts: Vec<&str> = key.split('/').collect();
    parts.pop();
    let mut outside = false;
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    outside = true;
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    if outside {
        return format!("{REPO}/{joined}{anchor}");
    }
    let page = joined
        .strip_suffix(".md")
        .or_else(|| joined.strip_suffix(".html"))
        .unwrap_or(&joined);
    let page = match page.strip_suffix("index") {
        Some(dir) if dir.is_empty() || dir.ends_with('/') => format!("/docs/{dir}"),
        _ => format!("/docs/{page}"),
    };
    format!("{page}{anchor}")
}

/// A file of `docs/` by its path (`guide/install.md`, `architecture.svg`).
pub fn file(path: &str) -> Option<&'static [u8]> {
    files::FILES
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, bytes)| *bytes)
}

/// Every page, as paths without `.md`.
pub fn pages() -> impl Iterator<Item = &'static str> {
    files::FILES
        .iter()
        .filter_map(|(p, _)| p.strip_suffix(".md"))
}

/// What a request under `/docs/` is.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// A rendered page.
    Page(String),
    /// A picture or other file, with its content type.
    File(&'static [u8], &'static str),
    /// The same page lives at another path (a folder without its `/`, or `x.html`).
    Moved(String),
    NotFound,
}

/// Look up `path`, the part after `/docs/` (`guide/install`, `guide/`, `tutorial.html`).
/// `note` is shown at the top of the page (where a help link came from).
pub fn find(path: &str, note: Option<&str>) -> Found {
    let path = path.trim_start_matches('/');
    if let Some(bytes) = path.strip_suffix(".svg").and_then(|_| file(path)) {
        return Found::File(bytes, "image/svg+xml");
    }
    // `x.md` and `x.html` (links written for GitHub and for GitHub Pages) are `x`.
    for ext in [".md", ".html"] {
        if let Some(stem) = path.strip_suffix(ext) {
            let stem = stem.strip_suffix("/index").unwrap_or(stem);
            return if stem == "index" || stem.is_empty() {
                Found::Moved("/docs/".into())
            } else if is_page(&format!("{stem}/index")) {
                Found::Moved(format!("/docs/{stem}/"))
            } else if is_page(stem) {
                Found::Moved(format!("/docs/{stem}"))
            } else {
                Found::NotFound
            };
        }
    }
    let key = if path.is_empty() {
        "index".to_string()
    } else if let Some(dir) = path.strip_suffix('/') {
        format!("{dir}/index")
    } else if is_page(&format!("{path}/index")) {
        // Relative links on a folder's page need its trailing `/`.
        return Found::Moved(format!("/docs/{path}/"));
    } else {
        path.to_string()
    };
    match file(&format!("{key}.md")) {
        Some(bytes) => Found::Page(render(&key, &String::from_utf8_lossy(bytes), note)),
        None => Found::NotFound,
    }
}

fn is_page(key: &str) -> bool {
    file(&format!("{key}.md")).is_some()
}

/// The page for one of Home Assistant's documentation paths (`/docs/automation/trigger/`,
/// `/integrations/hue/`), as linked from the frontend. Paths for things enbygg doesn't have go
/// to the page that says so, with what to use instead.
pub fn for_ha(path: &str) -> String {
    let p = path.trim_start_matches('/');
    let p = p.split(['#', '?']).next().unwrap_or_default();
    let first = |prefixes: &[&str]| prefixes.iter().any(|x| p.starts_with(x));
    let page = if p.is_empty() {
        "guide/"
    } else if first(&[
        "issues",
        "feature-requests",
        "latest-release-notes",
        "socials",
        "developers/credits",
        "community",
        "join-chat",
        "help",
        "blog",
    ]) {
        "guide/help"
    } else if first(&[
        "docs/templating",
        "docs/configuration/templating",
        "integrations/template",
    ]) {
        // Left out on purpose: the page says so, and what to use instead.
        "guide/not-in-enbygg#left-out-on-purpose"
    } else if first(&[
        "docs/automation",
        "docs/scripts",
        "docs/blueprint",
        "docs/scene",
        "integrations/automation",
        "integrations/script",
        "integrations/scene",
        "integrations/blueprint",
    ]) {
        "guide/automations"
    } else if first(&["docs/configuration/securing", "docs/configuration/remote"]) {
        "guide/phone-app#reaching-enbygg-from-outside"
    } else if first(&[
        "docs/configuration",
        "docs/tools",
        "integrations/homeassistant",
    ]) {
        "guide/configuration"
    } else if first(&[
        "docs/authentication",
        "docs/locked_out",
        "integrations/auth",
    ]) {
        "guide/users"
    } else if first(&["docs/energy", "integrations/energy"]) {
        "guide/energy"
    } else if first(&["docs/backup", "common-tasks", "integrations/backup"]) {
        "guide/backups"
    } else if first(&[
        "docs/organizing",
        "docs/dashboards",
        "dashboards",
        "docs/frontend",
    ]) {
        "guide/dashboards"
    } else if first(&[
        "integrations/history",
        "integrations/recorder",
        "integrations/logbook",
        "integrations/statistics",
        // The frontend's only long-term statistics link (`…/sensor/#long-term-statistics`; the
        // part after `#` never reaches the server).
        "contributors/core/entities/sensor",
    ]) {
        "guide/history"
    } else if first(&["getting-started", "installation", "docs/installation"]) {
        "guide/install"
    } else if first(&["companion", "iOS", "android", "integrations/mobile_app"]) {
        "guide/phone-app"
    } else if first(&["contributors", "developers"]) {
        "writing-plugins"
    } else if first(&["docs/zigbee", "integrations/zha"]) {
        "guide/plugins/zigbee2mqtt"
    } else if let Some(rest) = p.strip_prefix("integrations/") {
        let domain = rest.split('/').next().unwrap_or_default();
        match domain {
            "dirigera" | "hue" | "shelly" | "mqtt" | "p1" | "modbus" | "ntfy" | "zigbee2mqtt"
            | "zwave" => {
                return format!("/docs/guide/plugins/{domain}");
            }
            "dsmr" | "dsmr_reader" | "p1_monitor" => "guide/plugins/p1",
            "ikea_dirigera" | "tradfri" => "guide/plugins/dirigera",
            "notify" => "guide/plugins/ntfy",
            "zwave_js" | "zwave_me" => "guide/plugins/zwave",
            _ => "guide/plugins/index",
        }
    } else {
        "guide/not-in-enbygg"
    };
    format!("/docs/{page}")
}

/// The page's title: its front matter's `title`, else its first heading.
fn title_of(markdown: &str) -> String {
    let (front, body) = split_front_matter(markdown);
    if let Some(t) = front.lines().find_map(|l| l.strip_prefix("title:")) {
        return t.trim().trim_matches('"').to_string();
    }
    body.lines()
        .find_map(|l| l.strip_prefix("# "))
        .unwrap_or("enbygg")
        .trim()
        .to_string()
}

fn split_front_matter(markdown: &str) -> (&str, &str) {
    if let Some(rest) = markdown.strip_prefix("---\n")
        && let Some(end) = rest.find("\n---\n")
    {
        return (&rest[..end], &rest[end + 5..]);
    }
    ("", markdown)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The page `key` (path without `.md`) in the guide's layout.
fn render(key: &str, markdown: &str, note: Option<&str>) -> String {
    let title = title_of(markdown);
    let (_, body) = split_front_matter(markdown);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_FOOTNOTES);
    // Headings get ids, so `page#section` links work.
    let mut events: Vec<Event> = Vec::new();
    let mut in_heading: Option<(HeadingLevel, Vec<Event>)> = None;
    // For each open link, whether it leads out of the guide (its end is written as HTML).
    let mut links: Vec<bool> = Vec::new();
    for ev in Parser::new_ext(body, opts) {
        match ev {
            Event::Start(Tag::Heading { level, .. }) => in_heading = Some((level, Vec::new())),
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, inner)) = in_heading.take() {
                    let text: String = inner
                        .iter()
                        .filter_map(|e| match e {
                            Event::Text(t) | Event::Code(t) => Some(t.as_ref()),
                            _ => None,
                        })
                        .collect();
                    events.push(Event::Start(Tag::Heading {
                        level,
                        id: Some(slug(&text).into()),
                        classes: Vec::new(),
                        attrs: Vec::new(),
                    }));
                    events.extend(inner);
                    events.push(Event::End(TagEnd::Heading(level)));
                }
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let dest = link(key, &dest_url);
                // A link out of the guide opens in a new tab: in the sidebar's Docs panel it
                // would open inside the frame, and most sites refuse to be framed.
                let outside = dest.starts_with("http://") || dest.starts_with("https://");
                links.push(outside);
                let ev = if outside {
                    let title = if title.is_empty() {
                        String::new()
                    } else {
                        format!(" title=\"{}\"", escape(&title))
                    };
                    Event::Html(
                        format!(
                            "<a href=\"{}\"{title} target=\"_blank\" rel=\"noopener\">",
                            escape(&dest)
                        )
                        .into(),
                    )
                } else {
                    Event::Start(Tag::Link {
                        link_type,
                        dest_url: dest.into(),
                        title,
                        id,
                    })
                };
                match &mut in_heading {
                    Some((_, inner)) => inner.push(ev),
                    None => events.push(ev),
                }
            }
            Event::End(TagEnd::Link) => {
                let ev = if links.pop().unwrap_or(false) {
                    Event::Html("</a>".into())
                } else {
                    Event::End(TagEnd::Link)
                };
                match &mut in_heading {
                    Some((_, inner)) => inner.push(ev),
                    None => events.push(ev),
                }
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let ev = Event::Start(Tag::Image {
                    link_type,
                    dest_url: link(key, &dest_url).into(),
                    title,
                    id,
                });
                match &mut in_heading {
                    Some((_, inner)) => inner.push(ev),
                    None => events.push(ev),
                }
            }
            other => match &mut in_heading {
                Some((_, inner)) => inner.push(other),
                None => events.push(other),
            },
        }
    }
    let mut content = String::new();
    html::push_html(&mut content, events.into_iter());

    let mut nav = String::new();
    for (section, pages) in NAV {
        let _ = write!(nav, "<h3>{}</h3><ul>", escape(section));
        for (name, page) in *pages {
            let href = match page.strip_suffix("/index") {
                Some(dir) => format!("/docs/{dir}/"),
                None => format!("/docs/{page}"),
            };
            let here = if *page == key { " class=\"here\"" } else { "" };
            let _ = write!(
                nav,
                "<li><a href=\"{href}\"{here}>{}</a></li>",
                escape(name)
            );
        }
        nav.push_str("</ul>");
    }
    let note = note
        .map(|n| format!("<p class=\"note\">{}</p>", escape(n)))
        .unwrap_or_default();
    let source = format!("{SOURCE}/{key}.md");
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · enbygg</title>
<link rel="icon" href="/static/icons/favicon.ico">
<style>{STYLE}</style></head>
<body><header><a class="home" href="/">enbygg</a><a href="/docs/">Guide</a></header>
<script>
// In the sidebar's Docs panel (a frame that may not lead the page away) the app is right
// there: the name is just a name.
if (window.self !== window.top) {{
  const a = document.querySelector("a.home");
  const s = document.createElement("span");
  s.className = "home";
  s.textContent = a.textContent;
  a.replaceWith(s);
}}
</script>
<div class="wrap"><nav>{nav}</nav>
<main>{note}{content}<footer><a href="{source}" target="_blank" rel="noopener">Edit this page on GitHub</a></footer></main></div>
</body></html>"#,
        title = escape(&title),
    )
}

/// A heading's id, as GitHub makes them: lower case, punctuation dropped, each space a `-`.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            out.extend(c.to_lowercase());
        } else if c == ' ' {
            out.push('-');
        }
    }
    out
}

/// The rust colour (#B7410E) is the server's theme colour.
const STYLE: &str = concat!(
    ":root{--rust:#B7410E;--ink:#1d1b19;--muted:#5c5650;--line:#e4ded8;--bg:#fdfcfb;--code:#f3efea}",
    "@media (prefers-color-scheme:dark){:root{--ink:#ece7e2;--muted:#a8a099;--line:#3a3430;",
    "--bg:#191614;--code:#26211e}}",
    "*{box-sizing:border-box}html{font:16px/1.6 system-ui,-apple-system,'Segoe UI',Roboto,",
    "sans-serif;color:var(--ink);background:var(--bg)}body{margin:0}",
    "header{display:flex;gap:1.5rem;align-items:center;padding:.7rem 1.5rem;",
    "border-bottom:3px solid var(--rust)}header a{color:var(--ink);text-decoration:none}",
    "header .home{font-weight:700;font-size:1.2rem;color:var(--rust)}",
    ".wrap{display:flex;max-width:72rem;margin:0 auto}",
    "nav{flex:0 0 15rem;padding:1.5rem 1rem;font-size:.92rem;border-right:1px solid var(--line)}",
    "nav h3{font-size:.8rem;color:var(--muted);margin:1.4rem 0 .3rem}nav ul{list-style:none;",
    "margin:0;padding:0}nav a{display:block;padding:.15rem .5rem;border-radius:4px;",
    "color:var(--ink);text-decoration:none}nav a:hover{background:var(--code)}",
    "nav a.here{background:var(--rust);color:#fff}",
    "main{flex:1;min-width:0;padding:1.5rem 2.5rem 4rem;max-width:48rem}",
    "main a{color:var(--rust)}h1{font-size:2rem;line-height:1.2;margin:.5rem 0 1rem}",
    "h2{margin-top:2.2rem;padding-top:.6rem;border-top:1px solid var(--line)}",
    "code{font:.88em ui-monospace,SFMono-Regular,Menlo,monospace;background:var(--code);",
    "padding:.1em .3em;border-radius:3px}pre{background:var(--code);padding:.9rem 1rem;",
    "overflow-x:auto;border-radius:6px;line-height:1.45}pre code{padding:0;background:none}",
    "table{border-collapse:collapse;margin:1rem 0;font-size:.94rem}th,td{border:1px solid ",
    "var(--line);padding:.35rem .6rem;text-align:left;vertical-align:top}",
    "blockquote{margin:1rem 0;padding:.2rem 1rem;border-left:4px solid var(--rust);",
    "color:var(--muted)}img{max-width:100%}",
    ".note{background:var(--code);border-left:4px solid var(--rust);padding:.6rem 1rem}",
    "footer{margin-top:3rem;font-size:.85rem;color:var(--muted)}",
    "@media (max-width:52rem){.wrap{display:block}nav{border:0;border-bottom:1px solid ",
    "var(--line)}main{padding:1rem}}",
);

#[cfg(test)]
mod tests;
