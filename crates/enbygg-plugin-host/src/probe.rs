//! Running a plugin briefly, without a server, for command-line tools such as
//! `enbygg list ngenic`: what can the plugin see with this configuration?
//!
//! Only HTTP requests and timers are carried out, the requests checked against the manifest as
//! always. Entities, connections and saved data are not: the probe ends when no request or
//! timer is outstanding, when the plugin fails, or at the timeout.

use std::collections::BTreeMap;
use std::time::Duration;

use enbygg_plugin::{Action, Envelope, ErrorKind, Event, Json};
use tokio::task::JoinSet;

use crate::runtime::Factory;
use crate::{net, runner};

/// Run one instance of `factory` with `config` until it goes quiet. Returns every action it
/// asked for, in order, ending with its `fail` if it failed.
pub async fn probe(
    factory: &dyn Factory,
    config: Json,
    timeout: Duration,
) -> Result<Vec<Action>, String> {
    let mut instance = factory.create()?;
    let allowed = runner::allowed(factory.manifest(), &config);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut requests = JoinSet::new();
    let mut timers: BTreeMap<u32, tokio::time::Instant> = BTreeMap::new();
    let mut out = Vec::new();
    let mut next = Some(Event::Start {
        config,
        stored: None,
    });
    loop {
        if let Some(event) = next.take() {
            let actions = instance.handle(Envelope {
                now_ms: runner::now_ms(),
                event,
            })?;
            for action in actions {
                if let Action::Http { request, http } = &action {
                    let (request, http) = (*request, http.clone());
                    let check = net::target(&http.url).and_then(|t| {
                        if runner::permits(&allowed, &t.host, t.port) {
                            Ok(())
                        } else {
                            Err(net::err(
                                ErrorKind::NotPermitted,
                                format!(
                                    "{}:{} is not allowed by the plugin's manifest",
                                    t.host, t.port
                                ),
                            ))
                        }
                    });
                    requests.spawn(async move {
                        let result = match check {
                            Ok(()) => net::http(http).await,
                            Err(e) => Err(e),
                        };
                        Event::Response { request, result }
                    });
                }
                match &action {
                    Action::Timer { id, after_ms } => {
                        let at = tokio::time::Instant::now() + Duration::from_millis(*after_ms);
                        timers.insert(*id, at);
                    }
                    Action::CancelTimer { id } => {
                        timers.remove(id);
                    }
                    _ => {}
                }
                let failed = matches!(action, Action::Fail { .. });
                out.push(action);
                if failed {
                    return Ok(out);
                }
            }
        }
        let due = timers
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(id, at)| (*id, *at));
        if requests.is_empty() && due.is_none() {
            return Ok(out);
        }
        let too_late = || Err(format!("no answer within {} s", timeout.as_secs()));
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => return too_late(),
            done = requests.join_next(), if !requests.is_empty() => match done {
                Some(Ok(event)) => next = Some(event),
                Some(Err(e)) => return Err(e.to_string()),
                None => {}
            },
            () = tokio::time::sleep_until(due.map_or(deadline, |(_, at)| at)), if due.is_some() => {
                if let Some((id, _)) = due {
                    timers.remove(&id);
                    next = Some(Event::Timer { id });
                }
            }
        }
    }
}
