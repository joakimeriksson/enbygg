//! Pairing: the hub's OAuth-style flow with a button press, and where the result is kept.
//!
//! 1. `GET /v1/oauth/authorize` with a PKCE challenge returns a code.
//! 2. The user presses the action button on the bottom of the hub.
//! 3. `POST /v1/oauth/token` with the code and the PKCE verifier returns a long-lived token.
//!
//! The certificate seen in step 1 is pinned for step 3 and for every later connection.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::client::{Body, Error, Hub, hex, parse_hex};

/// What pairing produces.
#[derive(Clone, Debug, PartialEq)]
pub struct Credentials {
    pub token: String,
    pub fingerprint: [u8; 32],
}

/// PKCE verifier: 128 characters from the unreserved set.
fn verifier() -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut bytes = [0u8; 128];
    enbygg_core::ids::fill_random(&mut bytes);
    bytes
        .iter()
        .map(|b| SET[usize::from(*b) % SET.len()] as char)
        .collect()
}

fn challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Pair with the hub at `host`. `waiting` is called once the hub is waiting for the button.
/// Gives up after `timeout`.
pub async fn pair(
    host: &str,
    client_name: &str,
    timeout: Duration,
    waiting: impl FnOnce(),
) -> Result<Credentials, Error> {
    pair_with(Hub::new(host, None, None), client_name, timeout, waiting).await
}

#[doc(hidden)]
pub async fn pair_with(
    hub: Hub,
    client_name: &str,
    timeout: Duration,
    waiting: impl FnOnce(),
) -> Result<Credentials, Error> {
    let verifier = verifier();
    let query = format!(
        "/oauth/authorize?audience=homesmart.local&response_type=code&code_challenge={}&code_challenge_method=S256",
        challenge(&verifier)
    );
    let reply = hub.request("GET", &query, None).await?;
    let code = reply
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Json(format!("no code in {reply}")))?
        .to_string();
    // Pin what we just saw for the rest of pairing (absent only for the plain test transport).
    let fingerprint = hub.seen_fingerprint().unwrap_or([0; 32]);
    let hub = if hub.seen_fingerprint().is_some() {
        Hub::new(hub.host(), None, Some(fingerprint))
    } else {
        hub
    };
    waiting();
    let form = vec![
        ("code".to_string(), code),
        ("name".to_string(), client_name.to_string()),
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code_verifier".to_string(), verifier),
    ];
    let deadline = Instant::now() + timeout;
    loop {
        match hub
            .request("POST", "/oauth/token", Some(Body::Form(form.clone())))
            .await
        {
            Ok(v) => {
                if let Some(token) = v.get("access_token").and_then(Value::as_str) {
                    return Ok(Credentials {
                        token: token.to_string(),
                        fingerprint,
                    });
                }
                return Err(Error::Json(format!("no access_token in {v}")));
            }
            // Until the button is pressed the hub answers with an error status.
            Err(Error::Unauthorized | Error::Status(..)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(Error::Unauthorized | Error::Status(..)) => {
                return Err(Error::Io(
                    "the hub's button was not pressed in time; try again".into(),
                ));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Paired hubs, in `.storage/enbygg.dirigera` (readable by the owner only: it holds tokens).
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(storage_dir: &Path) -> Self {
        Self {
            path: storage_dir.join("enbygg.dirigera"),
        }
    }

    pub fn load(&self) -> BTreeMap<String, Credentials> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return BTreeMap::new();
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            tracing::warn!("dirigera: {} is not valid JSON", self.path.display());
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        if let Some(hubs) = v.pointer("/data/hubs").and_then(Value::as_object) {
            for (host, c) in hubs {
                let token = c.get("token").and_then(Value::as_str);
                let fp = c
                    .get("fingerprint")
                    .and_then(Value::as_str)
                    .and_then(parse_hex);
                if let (Some(token), Some(fingerprint)) = (token, fp) {
                    out.insert(
                        host.clone(),
                        Credentials {
                            token: token.to_string(),
                            fingerprint,
                        },
                    );
                }
            }
        }
        out
    }

    pub fn get(&self, host: &str) -> Option<Credentials> {
        self.load().remove(host)
    }

    pub fn save(&self, host: &str, creds: &Credentials) -> std::io::Result<()> {
        let mut all = self.load();
        all.insert(host.to_string(), creds.clone());
        let hubs: serde_json::Map<String, Value> = all
            .iter()
            .map(|(h, c)| {
                (
                    h.clone(),
                    json!({"token": c.token, "fingerprint": hex(&c.fingerprint)}),
                )
            })
            .collect();
        let body = serde_json::to_string_pretty(&json!({
            "version": 1,
            "key": "enbygg.dirigera",
            "data": {"hubs": hubs},
        }))?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge() {
        // RFC 7636, appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let v = verifier();
        assert_eq!(v.len(), 128);
        assert_ne!(v, verifier());
    }

    #[test]
    fn store_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "enbygg-dirigera-{}",
            enbygg_core::ids::random_hex(6)
        ));
        let store = Store::new(&dir);
        assert!(store.get("10.0.0.2").is_none());
        let c = Credentials {
            token: "secret".into(),
            fingerprint: [7; 32],
        };
        store.save("10.0.0.2", &c).unwrap();
        assert_eq!(store.get("10.0.0.2"), Some(c));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("enbygg.dirigera"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
