//! `enbygg`: a minimal Home Assistant core.
//!
//! ```text
//! enbygg [--config DIR] [--frontend DIR] [--port N] [--safe-mode] [--verbose]
//! enbygg plugins
//! ```

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use enbygg_core::{CoreConfig, Hass};
use enbygg_ha_api::auth::Auth;
use enbygg_ha_api::frontend::Frontend;
use enbygg_ha_api::{AppState, FRONTEND_VERSION, HA_VERSION};
use serde::{Deserialize, Serialize};

mod live;

const CONFIG_FILE: &str = "enbygg.toml";
const DEFAULT_FRONTEND: &str = ".cache/frontend/hass_frontend";

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Config {
    core: CoreConfig,
    http: HttpConfig,
    rules: RulesSection,
    /// `[history]`: what is recorded, how long each resolution is kept, and the size budget.
    history: enbygg_history::HistoryConfig,
    demo: DemoConfig,
    mqtt: MqttSection,
    /// `[plc_nodes]`: PLC programs on ESP32 nodes.
    plc_nodes: PlcNodesSection,
    /// Plugin instances: `[[plugin]]` sections with `use = "p1"` (built in) or
    /// `wasm = "plugins/x.wasm"`, plus the plugin's own settings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    plugin: Vec<toml::Table>,
    /// Older form of `[[plugin]] use = "dirigera"`; still read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dirigera: Vec<HubSection>,
}

/// `[mqtt]`: enbygg's own MQTT broker. With it on, Zigbee2MQTT can use enbygg as its broker, and
/// its devices appear on their own.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
struct MqttSection {
    broker: bool,
    bind: IpAddr,
    port: u16,
    /// Logins devices use (`zigbee2mqtt = "a-password"`). Without any, anyone on the network
    /// may connect.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    users: std::collections::BTreeMap<String, String>,
}

impl Default for MqttSection {
    fn default() -> Self {
        Self {
            broker: false,
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 1883,
            users: Default::default(),
        }
    }
}

/// `[plc_nodes]`: the MQTT broker enbygg's PLC nodes use. Without `host`, enbygg's own broker.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct PlcNodesSection {
    enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    /// `[[plc_nodes.modbus]]`: Modbus devices on the nodes' RS-485 buses.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    modbus: Vec<serde_json::Value>,
    /// The port firmware updates are served to the nodes on (8124); 0 turns updates off.
    #[serde(skip_serializing_if = "Option::is_none")]
    firmware_port: Option<u16>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct HubSection {
    host: String,
}

/// The plugins compiled into this build.
#[allow(unused_mut, clippy::vec_init_then_push)]
fn builtin_plugins() -> Vec<Arc<dyn enbygg_plugin_host::Factory>> {
    let mut out: Vec<Arc<dyn enbygg_plugin_host::Factory>> = Vec::new();
    #[cfg(feature = "p1")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_p1::P1>());
    #[cfg(feature = "dirigera")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_dirigera::Dirigera>());
    #[cfg(feature = "hue")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_hue::Hue>());
    #[cfg(feature = "modbus")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_modbus::Modbus>());
    #[cfg(feature = "ntfy")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_ntfy::Ntfy>());
    #[cfg(feature = "shelly")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_shelly::Shelly>());
    #[cfg(feature = "mqtt")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_mqtt::Mqtt>());
    #[cfg(feature = "ngenic")]
    out.push(enbygg_plugin_host::native::<enbygg_plugin_ngenic::Ngenic>());
    #[cfg(feature = "zigbee2mqtt")]
    out.push(enbygg_plugin_host::native::<
        enbygg_plugin_zigbee2mqtt::Zigbee2Mqtt,
    >());
    out
}

/// Turn `[[plugin]]` (and legacy `[[dirigera]]`) sections into instances. Problems are
/// returned as messages, and that section is skipped.
fn plugin_instances(
    config: &Config,
    config_dir: &Path,
) -> (Vec<(enbygg_plugin_host::InstanceSpec, String)>, Vec<String>) {
    let builtins = builtin_plugins();
    let mut sections: Vec<toml::Table> = config.plugin.clone();
    for hub in &config.dirigera {
        let mut t = toml::Table::new();
        t.insert("use".into(), "dirigera".into());
        t.insert("host".into(), hub.host.clone().into());
        sections.push(t);
    }
    let mut specs = Vec::new();
    let mut errors = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for (i, t) in sections.into_iter().enumerate() {
        let n = i + 1;
        let text = |k: &str| t.get(k).and_then(toml::Value::as_str).map(str::to_string);
        let (factory, base, source) = match (text("use"), text("wasm")) {
            (Some(name), None) => match builtins.iter().find(|f| f.manifest().id == name) {
                Some(f) => (f.clone(), name.clone(), format!("use {name}")),
                None => {
                    let known: Vec<String> =
                        builtins.iter().map(|f| f.manifest().id.clone()).collect();
                    errors.push(format!(
                        "plugin #{n}: no built-in plugin \"{name}\" (this build has: {})",
                        known.join(", ")
                    ));
                    continue;
                }
            },
            (None, Some(file)) => match load_wasm(&config_dir.join(&file)) {
                Ok((f, hash)) => {
                    let id = f.manifest().id.clone();
                    (f, id, format!("wasm {file} {hash:016x}"))
                }
                Err(e) => {
                    errors.push(format!("plugin #{n} ({file}): {e}"));
                    continue;
                }
            },
            _ => {
                errors.push(format!(
                    "plugin #{n}: set either `use = \"<built-in plugin>\"` or `wasm = \"<file>\"`"
                ));
                continue;
            }
        };
        // Devices sharing a gateway (Modbus units on one RS-485 bus) differ by `unit`.
        let unit = t.get("unit").map(|u| match u {
            toml::Value::String(s) => s.clone(),
            other => other.to_string(),
        });
        let id = text("id").unwrap_or_else(|| match (text("host"), unit) {
            (Some(h), Some(u)) => format!("{base}-{h}-{u}"),
            (Some(h), None) => format!("{base}-{h}"),
            _ => base.clone(),
        });
        let id = enbygg_plugin_host::instance_id(&id);
        if !ids.insert(id.clone()) {
            errors.push(format!(
                "plugin #{n}: another plugin section already has the id \"{id}\"; give one an `id`"
            ));
            continue;
        }
        let config = serde_json::to_value(&t).unwrap_or_default();
        // What makes the instance what it is: a change restarts it.
        let fingerprint = format!("{source} {} {config}", factory.manifest().version);
        specs.push((
            enbygg_plugin_host::InstanceSpec {
                id,
                factory,
                config,
            },
            fingerprint,
        ));
    }
    (specs, errors)
}

/// A `.wasm` plugin, and a hash of the file so a rebuilt one is noticed.
#[cfg(feature = "wasm")]
fn load_wasm(path: &Path) -> Result<(Arc<dyn enbygg_plugin_host::Factory>, u64), String> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    Ok((
        Arc::new(enbygg_plugin_host::Wasm::load(&bytes)?),
        h.finish(),
    ))
}

#[cfg(not(feature = "wasm"))]
fn load_wasm(_path: &Path) -> Result<(Arc<dyn enbygg_plugin_host::Factory>, u64), String> {
    Err("this build of enbygg cannot run WebAssembly plugins (feature `wasm`)".into())
}

/// `enbygg list <plugin>`: run the plugin briefly in its listing mode and print what it found.
/// Its settings come from its `[[plugin]]` section in `enbygg.toml` (so secrets such as tokens
/// need not be typed on the command line), overridden by `key=value` arguments.
async fn list(
    config_dir: &Path,
    plugin: &str,
    settings: &[(String, String)],
) -> Result<(), String> {
    let factory = builtin_plugins()
        .into_iter()
        .find(|f| f.manifest().id == plugin)
        .ok_or(format!(
            "no built-in plugin `{plugin}`; `enbygg plugins` lists them"
        ))?;
    if !factory.manifest().config.iter().any(|c| c.key == "list") {
        return Err(format!("the `{plugin}` plugin cannot list what it sees"));
    }
    let mut config = serde_json::Map::new();
    let path = config_dir.join(CONFIG_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        // No file: the settings come from the command line.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if let Some(text) = text {
        let file: Config = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let section = file
            .plugin
            .iter()
            .find(|t| t.get("use").and_then(toml::Value::as_str) == Some(plugin));
        if let Some(serde_json::Value::Object(m)) =
            section.and_then(|t| serde_json::to_value(t).ok())
        {
            config = m;
        }
    }
    for (k, v) in settings {
        config.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    config.insert("list".into(), serde_json::Value::Bool(true));
    let actions = enbygg_plugin_host::probe(
        &*factory,
        serde_json::Value::Object(config),
        // Plugins pace their requests (Ngenic: one every 2 s), so a large account takes a while.
        std::time::Duration::from_secs(1800),
    )
    .await?;
    for a in actions {
        match a {
            enbygg_plugin::Action::Log { level, message } => match level {
                enbygg_plugin::Level::Warn => eprintln!("warning: {message}"),
                enbygg_plugin::Level::Error => eprintln!("error: {message}"),
                _ => println!("{message}"),
            },
            enbygg_plugin::Action::Notify { message } => println!("{message}"),
            enbygg_plugin::Action::Fail { message } => return Err(message),
            _ => {}
        }
    }
    Ok(())
}

/// `enbygg plugins`: what is built in, and how to configure it.
fn print_plugins() {
    println!("Built-in plugins (add a [[plugin]] section to enbygg.toml with `use = \"<id>\"`):\n");
    for f in builtin_plugins() {
        let m = f.manifest();
        println!("  {:<10} {} {}: {}", m.id, m.name, m.version, m.description);
        for c in &m.config {
            let req = if c.required { "required" } else { "optional" };
            println!("  {:<10}   {:<8} {req}: {}", "", c.key, c.help);
        }
        println!();
    }
    println!(
        "WebAssembly plugins (`wasm = \"plugins/<file>.wasm\"` instead of `use`): {}",
        if cfg!(feature = "wasm") {
            "supported"
        } else {
            "not in this build"
        }
    );
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
struct RulesSection {
    enabled: bool,
    /// Directory with `.rules` and `.st` files, relative to the config directory.
    dir: PathBuf,
    /// How cyclic PLC programs are scheduled: "exact" skips the scans that would change
    /// nothing, with identical results; "fast" also reacts at once; "off" scans every cycle.
    events: String,
}

impl Default for RulesSection {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: PathBuf::from("rules"),
            events: "exact".into(),
        }
    }
}

/// Example rule files, written when the rules directory is first created.
const EXAMPLES: &[(&str, &str)] = &[
    ("home.rules", include_str!("../examples-rules/home.rules")),
    (
        "living_room.st",
        include_str!("../examples-rules/living_room.st"),
    ),
];

fn start_rules(hass: &Hass, config_dir: &Path, section: &RulesSection, demo: bool) {
    let dir = config_dir.join(&section.dir);
    if !dir.exists() {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::error!("rules: cannot create {}: {e}", dir.display());
            return;
        }
        for (name, text) in EXAMPLES {
            // The examples use the demo's entities; without the demo they start commented out.
            let text = if demo {
                (*text).to_string()
            } else {
                let prefix = if name.ends_with(".st") { "// " } else { "# " };
                let mut out =
                    format!("{prefix}Example (commented out: it uses the demo's entities).\n");
                for line in text.lines() {
                    out.push_str(prefix);
                    out.push_str(line);
                    out.push('\n');
                }
                out
            };
            if let Err(e) = std::fs::write(dir.join(name), text) {
                tracing::warn!("rules: cannot write example {name}: {e}");
            }
        }
        tracing::info!("rules: wrote example rules to {}", dir.display());
    }
    enbygg_rules::runner::start(
        hass,
        enbygg_rules::RulesConfig {
            dir,
            retain_file: config_dir.join(".storage").join("enbygg.rules.retain"),
            compilers: vec![
                Arc::new(enbygg_rules_dsl::DslCompiler),
                Arc::new(enbygg_rules::StCompiler),
            ],
            options: enbygg_rules::Options {
                events: enbygg_rules::code::EventMode::parse(&section.events).unwrap_or_else(|| {
                    tracing::warn!(
                        "rules: events = {:?} is not \"exact\", \"fast\" or \"off\"; using \"exact\"",
                        section.events
                    );
                    enbygg_rules::code::EventMode::Exact
                }),
                ..enbygg_rules::Options::default()
            },
        },
    );
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
struct HttpConfig {
    bind: IpAddr,
    port: u16,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 8123,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
struct DemoConfig {
    enabled: bool,
}

impl Default for DemoConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug)]
struct Args {
    config_dir: PathBuf,
    frontend: Option<PathBuf>,
    port: Option<u16>,
    safe_mode: bool,
    verbose: bool,
    command: Option<Command>,
}

#[derive(Debug, PartialEq)]
enum Command {
    Plugins,
    PlcKey(String),
    /// `enbygg list <plugin> [key=value …]`.
    List {
        plugin: String,
        settings: Vec<(String, String)>,
    },
}

const USAGE: &str = "\
enbygg: a minimal Home Assistant core

Usage: enbygg [options]
       enbygg plugins   List the built-in plugins and their settings
       enbygg plc-key ID   Print the key to give the PLC node ID
       enbygg list PLUGIN [KEY=VALUE ...]
                        Show what a plugin can reach (e.g. an Ngenic account's Tune systems
                        and nodes), using its [[plugin]] section in enbygg.toml; KEY=VALUE
                        overrides a setting

Options:
  --config DIR     Configuration directory (default: ./config)
  --frontend DIR   hass_frontend directory (default: $ENBYGG_FRONTEND, then ./.cache/frontend/hass_frontend)
  --port N         HTTP port (overrides enbygg.toml)
  --safe-mode      Start without integrations
  --verbose        Debug logging
  --version        Print versions
  --help           This text

Environment:
  ENBYGG_ADMIN_PASSWORD   Password for the owner account created on first start";

fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Option<Args>, String> {
    let mut args = Args {
        config_dir: PathBuf::from("config"),
        frontend: std::env::var_os("ENBYGG_FRONTEND").map(PathBuf::from),
        port: None,
        safe_mode: false,
        verbose: false,
        command: None,
    };
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--config" => args.config_dir = PathBuf::from(value("--config")?),
            "--frontend" => args.frontend = Some(PathBuf::from(value("--frontend")?)),
            "--port" => {
                let v = value("--port")?;
                args.port = Some(v.parse().map_err(|_| format!("invalid port: {v}"))?);
            }
            "--safe-mode" => args.safe_mode = true,
            "--verbose" | "-v" => args.verbose = true,
            "--version" | "-V" => {
                println!(
                    "enbygg {} (HA API {HA_VERSION}, frontend {FRONTEND_VERSION})",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(None);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(None);
            }
            "plugins" => args.command = Some(Command::Plugins),
            "plc-key" => args.command = Some(Command::PlcKey(value("plc-key")?)),
            "list" => {
                args.command = Some(Command::List {
                    plugin: value("list")?,
                    settings: Vec::new(),
                })
            }
            other if !other.starts_with('-') && other.contains('=') => {
                let Some(Command::List { settings, .. }) = &mut args.command else {
                    return Err(format!("unknown option: {other}\n\n{USAGE}"));
                };
                if let Some((k, v)) = other.split_once('=') {
                    settings.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            other => return Err(format!("unknown option: {other}\n\n{USAGE}")),
        }
    }
    if args.frontend.is_none() && Path::new(DEFAULT_FRONTEND).join("index.html").exists() {
        args.frontend = Some(PathBuf::from(DEFAULT_FRONTEND));
    }
    Ok(Some(args))
}

/// Read `enbygg.toml`, writing the defaults on first start so there is something to edit.
#[cfg(test)]
fn load_config(dir: &Path) -> Result<Config, String> {
    load_config_text(dir).map(|(c, _)| c)
}

/// [`load_config`], and the text it read, so a change made while starting isn't missed.
fn load_config_text(dir: &Path) -> Result<(Config, Option<String>), String> {
    let path = dir.join(CONFIG_FILE);
    match std::fs::read_to_string(&path) {
        // Placed by line and column, without quoting the line: it may hold a password.
        Ok(text) => match toml::from_str(&text) {
            Ok(c) => Ok((c, Some(text))),
            Err(e) => Err(format!(
                "{}: {}",
                path.display(),
                live::parse_error(&e, &text)
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let config = Config::default();
            let text = toml::to_string_pretty(&config).map_err(|e| e.to_string())?;
            let header = "# enbygg configuration. See docs/design.md.\n\n";
            std::fs::write(&path, format!("{header}{text}"))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            tracing::info!("wrote default configuration to {}", path.display());
            Ok((config, None))
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

async fn run(args: Args) -> Result<(), String> {
    std::fs::create_dir_all(&args.config_dir)
        .map_err(|e| format!("{}: {e}", args.config_dir.display()))?;
    let config_dir = std::fs::canonicalize(&args.config_dir).unwrap_or(args.config_dir.clone());
    let (config, config_text) = load_config_text(&config_dir)?;

    let hass = Hass::new(config.core.clone());
    // Before any integration: entities keep their ids, names and areas from last time.
    hass.enable_storage(enbygg_core::storage::Store::new(&config_dir));
    enbygg_core::domains::setup(&hass);
    // Before any integration, so every state they set is recorded.
    let history = enbygg_history::start(&hass, &config_dir, config.history.clone());
    if args.safe_mode {
        tracing::warn!("safe mode: no integrations loaded");
    } else if config.demo.enabled {
        #[cfg(feature = "demo")]
        enbygg_demo::setup(&hass).map_err(|e| format!("demo: {e}"))?;
    }

    #[cfg(feature = "broker")]
    let broker = if config.mqtt.broker && !args.safe_mode {
        Some(start_broker(&config.mqtt, &config_dir).await?)
    } else {
        None
    };

    #[cfg(feature = "broker")]
    let broker_client = broker.as_ref().map(|(_, c)| c.clone());
    #[cfg(not(feature = "broker"))]
    let broker_client: Option<serde_json::Value> = None;
    let mut live = live::Live::new(
        &hass,
        &config_dir,
        config.clone(),
        config_text,
        broker_client,
    );
    if !args.safe_mode {
        let (specs, errors) = plugin_instances(&config, &config_dir);
        for e in errors {
            tracing::error!("enbygg.toml: {e}");
        }
        live.start_plugins(specs);
    }

    if config.core.latitude == 0.0 && config.core.longitude == 0.0 {
        tracing::warn!("set latitude and longitude in enbygg.toml: sunrise and sunset use them");
    }
    enbygg_core::domains::sun::setup(&hass);

    #[cfg(feature = "plc-nodes")]
    if config.plc_nodes.enabled && !args.safe_mode {
        live.plc = Some(start_plc_nodes(&hass, &config, &config_dir)?);
    }
    if args.safe_mode {
        tracing::warn!("safe mode: changes to enbygg.toml apply at the next start");
    } else {
        live.watch(config_dir.join(CONFIG_FILE));
    }

    if config.rules.enabled && !args.safe_mode {
        let demo = config.demo.enabled && cfg!(feature = "demo");
        start_rules(&hass, &config_dir, &config.rules, demo);
    }

    let auth = Arc::new(Auth::load(&config_dir));
    let password = std::env::var("ENBYGG_ADMIN_PASSWORD").ok();
    match auth.create_owner_if_needed(password) {
        Ok(Some((user, pw))) => tracing::warn!(
            "created the owner account: username `{user}`, password `{pw}`; change it under Profile"
        ),
        Ok(None) => {}
        Err(e) => return Err(format!("creating the owner account: {e:?}")),
    }

    let frontend = match &args.frontend {
        Some(dir) => match Frontend::load(dir) {
            Ok(f) => {
                tracing::info!("serving the frontend from {}", dir.display());
                Some(f)
            }
            Err(e) => {
                tracing::warn!("no frontend at {} ({e}); API only", dir.display());
                None
            }
        },
        None => {
            tracing::warn!("no frontend; run scripts/fetch-frontend.sh for the HA UI. API only");
            None
        }
    };

    let state =
        AppState::new(hass.clone(), auth, &config_dir, frontend).with_history(history.clone());
    let addr = SocketAddr::new(config.http.bind, args.port.unwrap_or(config.http.port));
    let served = enbygg_ha_api::serve(state, addr, shutdown_signal())
        .await
        .map_err(|e| format!("HTTP server on {addr}: {e}"));
    hass.flush();
    if let Some(h) = &history {
        h.flush();
    }
    #[cfg(feature = "broker")]
    if let Some((b, _)) = &broker {
        b.flush();
    }
    served
}

/// Start the built-in broker. Returns it and the config for enbygg's own MQTT client.
#[cfg(feature = "broker")]
async fn start_broker(
    section: &MqttSection,
    config_dir: &Path,
) -> Result<(enbygg_mqtt_broker::Broker, serde_json::Value), String> {
    let listen = SocketAddr::new(section.bind, section.port);
    let broker = enbygg_mqtt_broker::Broker::start(enbygg_mqtt_broker::Config {
        listen,
        users: section.users.clone(),
        retained_file: Some(config_dir.join(".storage").join("mqtt.retained")),
        ..Default::default()
    })
    .await
    .map_err(|e| format!("MQTT broker on {listen}: {e}"))?;
    let mut client = serde_json::json!({"host": "127.0.0.1", "port": broker.local_addr().port()});
    if section.users.is_empty() {
        tracing::warn!(
            "MQTT broker on {listen} accepts anyone on the network; add logins under [mqtt.users] in enbygg.toml"
        );
    } else {
        // A login of its own for enbygg's client, new each start.
        let password = enbygg_core::ids::random_hex(16);
        broker.add_user("enbygg", &password);
        client["username"] = "enbygg".into();
        client["password"] = password.into();
    }
    tracing::info!("MQTT broker listening on {listen}");
    Ok((broker, client))
}

/// Ctrl-C, or SIGTERM from systemd or Docker.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    tracing::info!("shutting down");
}

#[cfg(feature = "plc-nodes")]
fn start_plc_nodes(
    hass: &enbygg_core::Hass,
    config: &Config,
    config_dir: &Path,
) -> Result<enbygg_plc_nodes::PlcNodes, String> {
    let s = &config.plc_nodes;
    let own = config.mqtt.broker && s.host.is_none();
    if s.host.is_none() && !config.mqtt.broker {
        return Err("[plc_nodes] needs a broker: set host, or turn on [mqtt] broker = true".into());
    }
    let broker = enbygg_plc_nodes::BrokerConfig {
        host: s.host.clone().unwrap_or_else(|| "127.0.0.1".into()),
        port: s.port.unwrap_or(if own { config.mqtt.port } else { 1883 }),
        username: s.username.clone(),
        password: s.password.clone(),
        client_id: format!("enbygg-plc-{}", enbygg_core::ids::random_hex(4)),
    };
    enbygg_plc_nodes::start(
        hass,
        enbygg_plc_nodes::PlcNodesConfig {
            broker,
            storage: config_dir.join(".storage").join("enbygg.plc_nodes"),
            modbus: enbygg_plc_nodes::modbus::devices(&s.modbus)?,
            firmware_dir: config_dir.join("firmware"),
            firmware_port: s
                .firmware_port
                .unwrap_or(enbygg_plc_nodes::firmware::DEFAULT_PORT),
        },
    )
}

#[cfg(feature = "plc-nodes")]
fn print_plc_key(config_dir: &Path, node: &str) -> Result<(), String> {
    let storage = config_dir.join(".storage").join("enbygg.plc_nodes");
    println!("{}", enbygg_plc_nodes::node_key_hex(&storage, node)?);
    Ok(())
}

#[cfg(not(feature = "plc-nodes"))]
fn print_plc_key(_: &Path, _: &str) -> Result<(), String> {
    Err("this build has no PLC node support (feature plc-nodes)".into())
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::fmt()
        .with_target(false)
        .with_max_level(if args.verbose {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .init();
    // One thread is plenty for a home and keeps memory low (docs/design.md §9).
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = match args.command {
        Some(Command::Plugins) => {
            print_plugins();
            Ok(())
        }
        Some(Command::PlcKey(node)) => print_plc_key(&args.config_dir, &node),
        Some(Command::List {
            ref plugin,
            ref settings,
        }) => runtime.block_on(list(&args.config_dir, plugin, settings)),
        None => runtime.block_on(run(args)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Result<Option<Args>, String> {
        parse_args(v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_options() {
        let a = args(&["--config", "/tmp/x", "--port", "9000", "--safe-mode"])
            .unwrap()
            .unwrap();
        assert_eq!(a.config_dir, PathBuf::from("/tmp/x"));
        assert_eq!(a.port, Some(9000));
        assert!(a.safe_mode);
        assert!(args(&["--port", "x"]).is_err());
        assert!(args(&["--bogus"]).is_err());
        assert!(args(&["--config"]).is_err());
        let a = args(&["plugins"]).unwrap().unwrap();
        assert_eq!(a.command, Some(Command::Plugins));
        let a = args(&["--config", "/c", "list", "ngenic", "tunes=a,b"])
            .unwrap()
            .unwrap();
        assert_eq!(
            a.command,
            Some(Command::List {
                plugin: "ngenic".into(),
                settings: vec![("tunes".into(), "a,b".into())]
            })
        );
        assert!(args(&["list"]).is_err());
        assert!(args(&["tunes=a"]).is_err());
    }

    #[test]
    fn a_mistake_at_start_is_placed_without_quoting_the_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            "[[plugin]]\nuse = \"p1\"\npassword = \"hunter2\n",
        )
        .unwrap();
        let e = load_config(dir.path()).unwrap_err();
        assert!(!e.contains("hunter2"), "{e}");
        assert!(e.contains("line 3,"), "{e}");
    }

    #[test]
    fn plugin_sections_in_config() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_config(dir.path()).unwrap();
        assert!(first.plugin.is_empty());
        let text = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert!(
            !text.contains("plugin") && !text.contains("dirigera"),
            "no empty sections"
        );
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            format!(
                "{text}\n[[plugin]]\nuse = \"p1\"\nhost = \"10.0.0.9\"\nport = 2001\n\n\
                 [[plugin]]\nuse = \"nope\"\n\n[[plugin]]\nwasm = \"missing.wasm\"\n\n\
                 [[plugin]]\nuse = \"p1\"\nhost = \"10.0.0.9\"\n\n\
                 [[dirigera]]\nhost = \"192.168.1.40\"\n"
            ),
        )
        .unwrap();
        let c = load_config(dir.path()).unwrap();
        let (specs, errors) = plugin_instances(&c, dir.path());
        let ids: Vec<&str> = specs.iter().map(|s| s.0.id.as_str()).collect();
        assert_eq!(ids, ["p1-10.0.0.9", "dirigera-192.168.1.40"]);
        assert_eq!(specs[0].0.config["port"], 2001);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].contains("no built-in plugin \"nope\""));
        assert!(errors[1].contains("missing.wasm"));
        assert!(errors[2].contains("already has the id"));
    }

    #[test]
    fn default_config_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_config(dir.path()).unwrap();
        assert!(dir.path().join(CONFIG_FILE).exists());
        let second = load_config(dir.path()).unwrap();
        assert_eq!(first.core, second.core);
        assert_eq!(second.http.port, 8123);
        std::fs::write(dir.path().join(CONFIG_FILE), "[http]\nport = \"x\"\n").unwrap();
        let err = load_config(dir.path()).unwrap_err();
        assert!(err.contains(CONFIG_FILE), "{err}");
    }

    #[cfg(feature = "ngenic")]
    #[tokio::test]
    async fn list_reports_a_config_it_cannot_read() {
        // Not missing but unreadable (here: a directory): say so, not "set `token`".
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(CONFIG_FILE)).unwrap();
        let err = list(dir.path(), "ngenic", &[]).await.unwrap_err();
        assert!(err.contains(CONFIG_FILE), "{err}");
        assert!(!err.contains("token"), "{err}");
    }
}
