//! Runs enbygg plugins.
//!
//! A plugin (see the `enbygg-plugin` SDK) is a state machine that never touches the network
//! itself. This crate is the other half: it delivers events, carries out the plugin's actions
//! (entities, connections, HTTP, timers, saved data), and supervises it.
//!
//! - **Two runtimes, one contract.** Plugins compiled into enbygg run as [`native`] code;
//!   `.wasm` plugins run in the [`Wasm`] sandbox (wasmi) with a fuel and memory budget.
//! - **The network on a leash.** Every connection and request is checked against the
//!   plugin's manifest (`"{host}:{port}"` patterns filled from its config). TLS certificates
//!   are pinned by SHA-256, trust on first use, or checked against public CAs for cloud APIs.
//! - **Probing.** [`probe`] runs a plugin for a moment without a server, so a command-line tool
//!   can show what it finds (`enbygg list ngenic`).
//! - **Crashes stay contained.** A panic, trap or runaway loop restarts that one instance on a
//!   5 s → 10 min backoff, with its entities `unavailable` meanwhile. A plugin that reports a
//!   permanent failure (bad config, changed certificate) is stopped with its message logged.
//! - **Entities keep their ids.** Each entity is registered as `(plugin id, "instance:key")`,
//!   so its `entity_id` and user settings survive restarts.

mod net;
mod probe;
mod runner;
mod runtime;

use std::path::Path;
use std::sync::Arc;

use enbygg_core::Hass;
use enbygg_plugin::Json;

pub use probe::probe;
#[cfg(feature = "wasm")]
pub use runtime::Wasm;
pub use runtime::{Factory, Instance, native};

/// One configured plugin instance.
pub struct InstanceSpec {
    /// Unique among instances, stable across restarts: it prefixes entity unique ids and names
    /// the saved-data file. Letters, digits, `.`, `-` and `_`.
    pub id: String,
    pub factory: Arc<dyn Factory>,
    /// The instance's config section, handed to the plugin in its start event.
    pub config: Json,
}

/// A safe instance id from free text: `p1-192.168.1.60`.
pub fn instance_id(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Start an instance. Its saved data lives in `storage_dir/enbygg.plugin.<id>` (owner-only).
pub fn start(hass: &Hass, spec: InstanceSpec, storage_dir: &Path) {
    let id = instance_id(&spec.id);
    let storage = storage_dir.join(format!("enbygg.plugin.{id}"));
    let m = spec.factory.manifest();
    tracing::info!("{id}: starting plugin {} {}", m.name, m.version);
    let (runner, rx) = runner::Runner::new(hass.clone(), id, spec.factory, spec.config, storage);
    tokio::spawn(runner.run(rx));
}

#[cfg(test)]
mod tests {
    #[test]
    fn instance_ids_are_file_safe() {
        assert_eq!(super::instance_id("p1-192.168.1.60"), "p1-192.168.1.60");
        assert_eq!(super::instance_id("dirigera/hub one"), "dirigera_hub_one");
    }
}
