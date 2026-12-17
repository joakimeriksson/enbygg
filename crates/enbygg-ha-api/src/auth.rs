//! Users and HA's OAuth2-style login: login flows, authorization codes (with PKCE), refresh
//! tokens and short-lived access tokens.
//!
//! Users and refresh tokens persist in `.storage/enbygg.auth`; refresh tokens are stored as
//! SHA-256 hashes. Access tokens are opaque, live in memory and expire after 30 minutes, like HA's.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use enbygg_core::Timestamp;
use enbygg_core::ids::{hex, random_hex};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::storage::Store;

pub const ACCESS_TOKEN_LIFETIME: Duration = Duration::from_secs(1800);
const FLOW_LIFETIME: Duration = Duration::from_secs(600);
const CODE_LIFETIME: Duration = Duration::from_secs(600);
/// HA uses 12; 10 keeps logins under a second on small ARM boards.
const BCRYPT_COST: u32 = 10;
const STORE_KEY: &str = "enbygg.auth";

/// Native apps may redirect to their own scheme (HA's `indieauth` allowlist).
const APP_CLIENTS: &[&str] = &[
    "https://home-assistant.io/iOS",
    "https://home-assistant.io/iOS/dev",
    "https://home-assistant.io/iOS/beta",
    "https://home-assistant.io/android",
];
const APP_REDIRECT: &str = "homeassistant://auth-callback";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub name: String,
    pub username: String,
    password_hash: String,
    pub is_owner: bool,
    pub is_admin: bool,
}

impl User {
    /// `auth/current_user`.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "is_owner": self.is_owner,
            "is_admin": self.is_admin,
            "credentials": [{"auth_provider_type": "homeassistant", "auth_provider_id": null}],
            "mfa_modules": [],
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RefreshToken {
    id: String,
    user_id: String,
    client_id: Option<String>,
    token_hash: String,
    created_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    users: Vec<User>,
    #[serde(default)]
    refresh_tokens: Vec<RefreshToken>,
}

struct Flow {
    client_id: String,
    code_challenge: Option<String>,
    created: Instant,
}

struct Code {
    user_id: String,
    client_id: String,
    code_challenge: Option<String>,
    created: Instant,
}

struct Access {
    user_id: String,
    refresh_id: String,
    expires: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// OAuth `invalid_request`.
    InvalidRequest(&'static str),
    /// OAuth `invalid_grant`.
    InvalidGrant(&'static str),
    /// Wrong username or password; the flow stays open.
    InvalidAuth,
    UnknownFlow,
    Storage(String),
}

impl AuthError {
    /// The OAuth error body for `/auth/token`.
    pub fn oauth_json(&self) -> Value {
        let (error, description) = match self {
            AuthError::InvalidRequest(d) => ("invalid_request", *d),
            AuthError::InvalidGrant(d) => ("invalid_grant", *d),
            AuthError::InvalidAuth | AuthError::UnknownFlow => ("invalid_grant", "Invalid code"),
            AuthError::Storage(_) => ("server_error", "Storage error"),
        };
        json!({"error": error, "error_description": description})
    }
}

pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

impl Tokens {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "access_token": self.access_token,
            "token_type": "Bearer",
            "expires_in": ACCESS_TOKEN_LIFETIME.as_secs(),
        });
        if let Some(r) = &self.refresh_token {
            v["refresh_token"] = r.clone().into();
            v["ha_auth_provider"] = "homeassistant".into();
        }
        v
    }
}

pub struct Auth {
    store: Store,
    stored: Mutex<Stored>,
    flows: Mutex<HashMap<String, Flow>>,
    codes: Mutex<HashMap<String, Code>>,
    access: Mutex<HashMap<String, Access>>,
}

fn sha256_hex(s: &str) -> String {
    hex(&Sha256::digest(s.as_bytes()))
}

/// `scheme://host[:port]` of a URL, or `None` when it has no scheme.
fn origin(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest[..host_end].is_empty() {
        return None;
    }
    Some(&url[..scheme.len() + 3 + host_end])
}

/// HA's `verify_redirect_uri`: same origin as the client id, or a known app's callback.
pub fn redirect_allowed(client_id: &str, redirect_uri: &str) -> bool {
    if APP_CLIENTS.contains(&client_id) && redirect_uri == APP_REDIRECT {
        return true;
    }
    matches!((origin(client_id), origin(redirect_uri)), (Some(a), Some(b)) if a == b)
}

/// PKCE S256: `BASE64URL(SHA256(verifier)) == challenge`.
fn pkce_ok(challenge: Option<&str>, verifier: Option<&str>) -> bool {
    match (challenge, verifier) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(c), Some(v)) => URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes())) == c,
    }
}

impl Auth {
    pub fn load(config_dir: &Path) -> Self {
        let store = Store::new(config_dir);
        let stored = store
            .load(STORE_KEY)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        Self {
            store,
            stored: Mutex::new(stored),
            flows: Mutex::new(HashMap::new()),
            codes: Mutex::new(HashMap::new()),
            access: Mutex::new(HashMap::new()),
        }
    }

    fn save(&self, stored: &Stored) -> Result<(), AuthError> {
        let v = serde_json::to_value(stored).map_err(|e| AuthError::Storage(e.to_string()))?;
        self.store
            .save(STORE_KEY, &v)
            .map_err(|e| AuthError::Storage(e.to_string()))
    }

    pub fn has_users(&self) -> bool {
        !self.stored.lock().users.is_empty()
    }

    pub fn user(&self, id: &str) -> Option<User> {
        self.stored
            .lock()
            .users
            .iter()
            .find(|u| u.id == id)
            .cloned()
    }

    pub fn add_user(
        &self,
        name: &str,
        username: &str,
        password: &str,
        owner: bool,
    ) -> Result<User, AuthError> {
        let username = username.trim().to_lowercase();
        if username.is_empty() || password.is_empty() {
            return Err(AuthError::InvalidRequest(
                "Username and password are required",
            ));
        }
        let password_hash =
            bcrypt::hash(password, BCRYPT_COST).map_err(|e| AuthError::Storage(e.to_string()))?;
        let mut stored = self.stored.lock();
        if stored.users.iter().any(|u| u.username == username) {
            return Err(AuthError::InvalidRequest("Username already exists"));
        }
        let user = User {
            id: random_hex(16),
            name: name.to_string(),
            username,
            password_hash,
            is_owner: owner,
            is_admin: true,
        };
        stored.users.push(user.clone());
        self.save(&stored)?;
        Ok(user)
    }

    /// First start: create the owner `admin` with `password`, or a random one. Returns the
    /// credentials to show once, or `None` when users already exist.
    pub fn create_owner_if_needed(
        &self,
        password: Option<String>,
    ) -> Result<Option<(String, String)>, AuthError> {
        if self.has_users() {
            return Ok(None);
        }
        let password = password.unwrap_or_else(|| random_hex(8));
        self.add_user("Admin", "admin", &password, true)?;
        Ok(Some(("admin".into(), password)))
    }

    pub fn start_login_flow(
        &self,
        client_id: &str,
        redirect_uri: Option<&str>,
        code_challenge: Option<String>,
    ) -> Result<String, AuthError> {
        if client_id.is_empty() {
            return Err(AuthError::InvalidRequest("Invalid client id"));
        }
        if let Some(r) = redirect_uri {
            if !redirect_allowed(client_id, r) {
                return Err(AuthError::InvalidRequest("Invalid redirect URI"));
            }
        }
        let flow_id = random_hex(16);
        let mut flows = self.flows.lock();
        flows.retain(|_, f| f.created.elapsed() < FLOW_LIFETIME);
        flows.insert(
            flow_id.clone(),
            Flow {
                client_id: client_id.to_string(),
                code_challenge,
                created: Instant::now(),
            },
        );
        Ok(flow_id)
    }

    /// Check credentials; on success the flow ends and an authorization code is returned.
    pub async fn finish_login_flow(
        &self,
        flow_id: &str,
        username: &str,
        password: &str,
        client_id: &str,
    ) -> Result<String, AuthError> {
        {
            let flows = self.flows.lock();
            match flows.get(flow_id) {
                Some(f) if f.created.elapsed() < FLOW_LIFETIME && f.client_id == client_id => {}
                _ => return Err(AuthError::UnknownFlow),
            }
        }
        let username = username.trim().to_lowercase();
        let user = self
            .stored
            .lock()
            .users
            .iter()
            .find(|u| u.username == username)
            .cloned();
        let Some(user) = user else {
            return Err(AuthError::InvalidAuth);
        };
        let hash = user.password_hash.clone();
        let password = password.to_string();
        // bcrypt is deliberately slow: keep it off the event loop.
        let ok =
            tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
                .await
                .unwrap_or(false);
        if !ok {
            return Err(AuthError::InvalidAuth);
        }
        let Some(flow) = self.flows.lock().remove(flow_id) else {
            return Err(AuthError::UnknownFlow);
        };
        let code = random_hex(16);
        let mut codes = self.codes.lock();
        codes.retain(|_, c| c.created.elapsed() < CODE_LIFETIME);
        codes.insert(
            code.clone(),
            Code {
                user_id: user.id,
                client_id: flow.client_id,
                code_challenge: flow.code_challenge,
                created: Instant::now(),
            },
        );
        Ok(code)
    }

    pub fn exchange_code(
        &self,
        client_id: &str,
        code: &str,
        code_verifier: Option<&str>,
    ) -> Result<Tokens, AuthError> {
        let Some(c) = self.codes.lock().remove(code) else {
            return Err(AuthError::InvalidRequest("Invalid code"));
        };
        if c.created.elapsed() >= CODE_LIFETIME || c.client_id != client_id {
            return Err(AuthError::InvalidRequest("Invalid code"));
        }
        if !pkce_ok(c.code_challenge.as_deref(), code_verifier) {
            return Err(AuthError::InvalidGrant("Invalid code verifier"));
        }
        let refresh = random_hex(64);
        let record = RefreshToken {
            id: random_hex(16),
            user_id: c.user_id,
            client_id: Some(client_id.to_string()),
            token_hash: sha256_hex(&refresh),
            created_at: Timestamp::now().as_micros(),
        };
        let access = self.issue_access(&record);
        let mut stored = self.stored.lock();
        stored.refresh_tokens.push(record);
        self.save(&stored)?;
        Ok(Tokens {
            access_token: access,
            refresh_token: Some(refresh),
        })
    }

    pub fn refresh(&self, client_id: &str, refresh_token: &str) -> Result<Tokens, AuthError> {
        let hash = sha256_hex(refresh_token);
        let record = self
            .stored
            .lock()
            .refresh_tokens
            .iter()
            .find(|r| r.token_hash == hash)
            .cloned();
        match record {
            Some(r) if r.client_id.as_deref() == Some(client_id) => Ok(Tokens {
                access_token: self.issue_access(&r),
                refresh_token: None,
            }),
            _ => Err(AuthError::InvalidGrant("Invalid refresh token")),
        }
    }

    /// Revoke a refresh token and every access token issued from it.
    pub fn revoke(&self, refresh_token: &str) {
        let hash = sha256_hex(refresh_token);
        let mut stored = self.stored.lock();
        let Some(pos) = stored
            .refresh_tokens
            .iter()
            .position(|r| r.token_hash == hash)
        else {
            return;
        };
        let record = stored.refresh_tokens.remove(pos);
        self.access.lock().retain(|_, a| a.refresh_id != record.id);
        if let Err(e) = self.save(&stored) {
            tracing::warn!("revoking a token: {e:?}");
        }
    }

    /// Change a user's password after checking the current one.
    pub async fn change_password(
        &self,
        user_id: &str,
        current: &str,
        new: &str,
    ) -> Result<(), AuthError> {
        if new.is_empty() {
            return Err(AuthError::InvalidRequest("The new password is empty"));
        }
        let Some(user) = self.user(user_id) else {
            return Err(AuthError::InvalidAuth);
        };
        let (current, new, hash) = (current.to_string(), new.to_string(), user.password_hash);
        let new_hash = tokio::task::spawn_blocking(move || {
            if bcrypt::verify(current, &hash).unwrap_or(false) {
                bcrypt::hash(new, BCRYPT_COST).ok()
            } else {
                None
            }
        })
        .await
        .ok()
        .flatten()
        .ok_or(AuthError::InvalidAuth)?;
        let mut stored = self.stored.lock();
        if let Some(u) = stored.users.iter_mut().find(|u| u.id == user_id) {
            u.password_hash = new_hash;
        }
        self.save(&stored)
    }

    fn issue_access(&self, refresh: &RefreshToken) -> String {
        let token = random_hex(32);
        let mut access = self.access.lock();
        access.retain(|_, a| a.expires > Instant::now());
        access.insert(
            token.clone(),
            Access {
                user_id: refresh.user_id.clone(),
                refresh_id: refresh.id.clone(),
                expires: Instant::now() + ACCESS_TOKEN_LIFETIME,
            },
        );
        token
    }

    /// The user an access token belongs to, if it is valid.
    pub fn validate(&self, access_token: &str) -> Option<User> {
        let user_id = {
            let access = self.access.lock();
            let a = access.get(access_token)?;
            if a.expires <= Instant::now() {
                return None;
            }
            a.user_id.clone()
        };
        self.user(&user_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_and_redirects() {
        assert_eq!(
            origin("http://ha.local:8123/"),
            Some("http://ha.local:8123")
        );
        assert_eq!(origin("http://ha.local?x"), Some("http://ha.local"));
        assert_eq!(origin("nope"), None);
        assert!(redirect_allowed(
            "http://ha:8123/",
            "http://ha:8123/?auth_callback=1"
        ));
        assert!(!redirect_allowed("http://ha:8123/", "http://evil/"));
        assert!(redirect_allowed(
            "https://home-assistant.io/iOS",
            APP_REDIRECT
        ));
    }

    #[test]
    fn pkce() {
        // RFC 7636 appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(pkce_ok(Some(challenge), Some(verifier)));
        assert!(!pkce_ok(Some(challenge), Some("wrong")));
        assert!(!pkce_ok(Some(challenge), None));
        assert!(pkce_ok(None, None));
    }

    #[tokio::test]
    async fn full_login() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::load(dir.path());
        let (user, pw) = auth
            .create_owner_if_needed(Some("secret".into()))
            .unwrap()
            .unwrap();
        assert_eq!((user.as_str(), pw.as_str()), ("admin", "secret"));
        assert!(auth.create_owner_if_needed(None).unwrap().is_none());

        let client = "http://ha.local/";
        let flow = auth
            .start_login_flow(client, Some("http://ha.local/?auth_callback=1"), None)
            .unwrap();
        assert_eq!(
            auth.finish_login_flow(&flow, "admin", "wrong", client)
                .await,
            Err(AuthError::InvalidAuth)
        );
        // The flow survives a wrong password.
        let code = auth
            .finish_login_flow(&flow, "Admin", "secret", client)
            .await
            .unwrap();
        let tokens = auth.exchange_code(client, &code, None).unwrap();
        assert!(
            auth.exchange_code(client, &code, None).is_err(),
            "codes are single-use"
        );
        let me = auth.validate(&tokens.access_token).unwrap();
        assert!(me.is_owner);

        let refresh = tokens.refresh_token.unwrap();
        let again = auth.refresh(client, &refresh).unwrap();
        assert!(auth.validate(&again.access_token).is_some());
        assert!(auth.refresh("http://other/", &refresh).is_err());

        // Persisted across restarts (refresh tokens; access tokens are memory only).
        let reloaded = Auth::load(dir.path());
        assert!(reloaded.refresh(client, &refresh).is_ok());

        auth.revoke(&refresh);
        assert!(auth.validate(&again.access_token).is_none());
        assert!(auth.refresh(client, &refresh).is_err());

        assert_eq!(
            auth.change_password(&me.id, "wrong", "new").await,
            Err(AuthError::InvalidAuth)
        );
        auth.change_password(&me.id, "secret", "new").await.unwrap();
        let flow = auth.start_login_flow(client, None, None).unwrap();
        assert!(
            auth.finish_login_flow(&flow, "admin", "new", client)
                .await
                .is_ok()
        );
    }
}
