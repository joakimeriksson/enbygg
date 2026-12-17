//! `enbygg`: a minimal Home Assistant core.
//!
//! ```text
//! enbygg [--config DIR] [--frontend DIR] [--port N] [--safe-mode] [--verbose]
//! enbygg pair-dirigera HOST [--config DIR]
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

const CONFIG_FILE: &str = "enbygg.toml";
const DEFAULT_FRONTEND: &str = ".cache/frontend/hass_frontend";

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Config {
    core: CoreConfig,
    http: HttpConfig,
    rules: RulesSection,
    demo: DemoConfig,
    /// IKEA DIRIGERA hubs: `[[dirigera]]` sections with a `host`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dirigera: Vec<HubSection>,
}

#[derive(Debug, Deserialize, Serialize)]
struct HubSection {
    host: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
struct RulesSection {
    enabled: bool,
    /// Directory with `.rules` and `.st` files, relative to the config directory.
    dir: PathBuf,
}

impl Default for RulesSection {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: PathBuf::from("rules"),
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
                let mut out =
                    String::from("# Example (commented out: it uses the demo's entities).\n");
                for line in text.lines() {
                    let prefix = if name.ends_with(".st") { "// " } else { "# " };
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
            options: enbygg_rules::Options::default(),
        },
    );
}

#[derive(Debug, Deserialize, Serialize)]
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

#[derive(Debug, Deserialize, Serialize)]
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
    PairDirigera(String),
}

const USAGE: &str = "\
enbygg: a minimal Home Assistant core

Usage: enbygg [options]
       enbygg pair-dirigera HOST [--config DIR]   Pair an IKEA DIRIGERA hub and add it to enbygg.toml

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
            "pair-dirigera" => args.command = Some(Command::PairDirigera(value("pair-dirigera")?)),
            other => return Err(format!("unknown option: {other}\n\n{USAGE}")),
        }
    }
    if args.frontend.is_none() && Path::new(DEFAULT_FRONTEND).join("index.html").exists() {
        args.frontend = Some(PathBuf::from(DEFAULT_FRONTEND));
    }
    Ok(Some(args))
}

/// Read `enbygg.toml`, writing the defaults on first start so there is something to edit.
fn load_config(dir: &Path) -> Result<Config, String> {
    let path = dir.join(CONFIG_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let config = Config::default();
            let text = toml::to_string_pretty(&config).map_err(|e| e.to_string())?;
            let header = "# enbygg configuration. See docs/design.md.\n\n";
            std::fs::write(&path, format!("{header}{text}"))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            tracing::info!("wrote default configuration to {}", path.display());
            Ok(config)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// `enbygg pair-dirigera HOST`: pair now, save the credentials, add the hub to enbygg.toml.
async fn pair_dirigera(args: &Args, host: &str) -> Result<(), String> {
    #[cfg(feature = "dirigera")]
    {
        std::fs::create_dir_all(&args.config_dir)
            .map_err(|e| format!("{}: {e}", args.config_dir.display()))?;
        let config = load_config(&args.config_dir)?;
        let store = enbygg_dirigera::Store::new(&args.config_dir.join(".storage"));
        println!("Connecting to the DIRIGERA hub at {host}…");
        let creds =
            enbygg_dirigera::pair(host, "enbygg", std::time::Duration::from_secs(120), || {
                println!(
                    "Now press the action button on the bottom of the hub (waiting 2 minutes)."
                );
            })
            .await
            .map_err(|e| format!("pairing with {host}: {e}"))?;
        store
            .save(host, &creds)
            .map_err(|e| format!("saving the credentials: {e}"))?;
        if !config.dirigera.iter().any(|h| h.host == host) {
            let path = args.config_dir.join(CONFIG_FILE);
            let mut text = std::fs::read_to_string(&path).unwrap_or_default();
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("\n[[dirigera]]\nhost = \"{host}\"\n"));
            std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        println!("Paired. The hub's devices appear the next time enbygg starts.");
        Ok(())
    }
    #[cfg(not(feature = "dirigera"))]
    {
        let _ = (args, host);
        Err("this build of enbygg has no DIRIGERA support (feature `dirigera`)".into())
    }
}

async fn run(args: Args) -> Result<(), String> {
    std::fs::create_dir_all(&args.config_dir)
        .map_err(|e| format!("{}: {e}", args.config_dir.display()))?;
    let config_dir = std::fs::canonicalize(&args.config_dir).unwrap_or(args.config_dir.clone());
    let config = load_config(&config_dir)?;

    let hass = Hass::new(config.core.clone());
    enbygg_core::domains::setup(&hass);
    if args.safe_mode {
        tracing::warn!("safe mode: no integrations loaded");
    } else if config.demo.enabled {
        #[cfg(feature = "demo")]
        enbygg_demo::setup(&hass).map_err(|e| format!("demo: {e}"))?;
    }

    if !args.safe_mode && !config.dirigera.is_empty() {
        #[cfg(feature = "dirigera")]
        enbygg_dirigera::setup(
            &hass,
            &config
                .dirigera
                .iter()
                .map(|h| h.host.clone())
                .collect::<Vec<_>>(),
            config_dir.join(".storage"),
        );
        #[cfg(not(feature = "dirigera"))]
        tracing::warn!("enbygg.toml lists DIRIGERA hubs, but this build has no DIRIGERA support");
    }

    if config.core.latitude == 0.0 && config.core.longitude == 0.0 {
        tracing::warn!("set latitude and longitude in enbygg.toml: sunrise and sunset use them");
    }
    enbygg_core::domains::sun::setup(&hass);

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

    let state = AppState::new(hass, auth, &config_dir, frontend);
    let addr = SocketAddr::new(config.http.bind, args.port.unwrap_or(config.http.port));
    enbygg_ha_api::serve(state, addr, async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutting down");
    })
    .await
    .map_err(|e| format!("HTTP server on {addr}: {e}"))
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
        Some(Command::PairDirigera(ref host)) => runtime.block_on(pair_dirigera(&args, host)),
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
        let a = args(&["pair-dirigera", "10.0.0.5", "--config", "c"])
            .unwrap()
            .unwrap();
        assert_eq!(a.command, Some(Command::PairDirigera("10.0.0.5".into())));
        assert!(args(&["pair-dirigera"]).is_err());
    }

    #[test]
    fn dirigera_hubs_in_config() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_config(dir.path()).unwrap();
        assert!(first.dirigera.is_empty());
        let text = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert!(
            !text.contains("dirigera"),
            "no empty section in the default file"
        );
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            format!("{text}\n[[dirigera]]\nhost = \"192.168.1.40\"\n"),
        )
        .unwrap();
        let c = load_config(dir.path()).unwrap();
        assert_eq!(c.dirigera[0].host, "192.168.1.40");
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
}
