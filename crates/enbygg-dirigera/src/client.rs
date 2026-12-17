//! Talking to the hub: HTTPS with the hub's own certificate pinned, and its event WebSocket.
//!
//! DIRIGERA serves its local API on port 8443 with a self-signed certificate. There is no CA to
//! check it against, so enbygg trusts the certificate seen when pairing (the user is pressing a
//! button on the hub at that moment) and from then on accepts only that certificate. A changed
//! certificate is an error that asks the user to pair again, never silently accepted.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

pub const PORT: u16 = 8443;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum Error {
    /// Network or TLS failure: worth retrying.
    Io(String),
    /// The hub presented a different certificate than at pairing.
    CertificateChanged,
    /// The token was refused: pair again.
    Unauthorized,
    /// Any other HTTP error status, with the body.
    Status(u16, String),
    Json(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::CertificateChanged => write!(
                f,
                "the hub's certificate changed since pairing; if the hub was reset, pair it again"
            ),
            Error::Unauthorized => write!(f, "the hub refused the token; pair it again"),
            Error::Status(code, body) => write!(f, "HTTP {code}: {body}"),
            Error::Json(e) => write!(f, "unexpected reply: {e}"),
        }
    }
}

fn io(e: impl std::fmt::Display) -> Error {
    Error::Io(e.to_string())
}

/// Accepts exactly one certificate (by SHA-256 of its DER), or, when pairing, any certificate,
/// recording which one was seen.
#[derive(Debug)]
struct Pinned {
    expected: Option<[u8; 32]>,
    seen: Mutex<Option<[u8; 32]>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        *self.seen.lock() = Some(fp);
        match self.expected {
            Some(e) if e != fp => Err(rustls::Error::General("certificate changed".into())),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A byte stream to the hub: TLS normally, plain TCP for tests against a mock hub.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Stream for T {}

/// One DIRIGERA hub.
#[derive(Clone)]
pub struct Hub {
    host: String,
    port: u16,
    token: Option<String>,
    tls: Option<Arc<Pinned>>,
}

impl Hub {
    /// A paired hub: only the certificate with fingerprint `fingerprint` is accepted.
    pub fn new(host: &str, token: Option<String>, fingerprint: Option<[u8; 32]>) -> Self {
        let provider = Arc::new(provider());
        Self {
            host: host.to_string(),
            port: PORT,
            token,
            tls: Some(Arc::new(Pinned {
                expected: fingerprint,
                seen: Mutex::new(None),
                provider,
            })),
        }
    }

    /// Plain HTTP on `port`: for tests against a mock hub only.
    #[doc(hidden)]
    pub fn plain_for_tests(host: &str, port: u16, token: Option<String>) -> Self {
        Self {
            host: host.to_string(),
            port,
            token,
            tls: None,
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn with_token(mut self, token: String) -> Self {
        self.token = Some(token);
        self
    }

    /// The certificate fingerprint seen on the last connection.
    pub fn seen_fingerprint(&self) -> Option<[u8; 32]> {
        self.tls.as_ref().and_then(|t| *t.seen.lock())
    }

    async fn connect(&self) -> Result<Box<dyn Stream>, Error> {
        let tcp =
            tokio::time::timeout(TIMEOUT, TcpStream::connect((self.host.as_str(), self.port)))
                .await
                .map_err(|_| Error::Io(format!("{}: connection timed out", self.host)))?
                .map_err(|e| Error::Io(format!("{}: {e}", self.host)))?;
        let _ = tcp.set_nodelay(true);
        let Some(pinned) = &self.tls else {
            return Ok(Box::new(tcp));
        };
        let config = rustls::ClientConfig::builder_with_provider(pinned.provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io)?
            .dangerous()
            .with_custom_certificate_verifier(pinned.clone())
            .with_no_client_auth();
        let name = ServerName::try_from(self.host.clone()).map_err(io)?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .map_err(|e| {
                if e.to_string().contains("certificate changed") {
                    Error::CertificateChanged
                } else {
                    Error::Io(format!("{}: TLS: {e}", self.host))
                }
            })?;
        Ok(Box::new(tls))
    }

    /// One HTTP request on a fresh connection. `form` sends a urlencoded body instead of JSON.
    pub async fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<Body>,
    ) -> Result<Value, Error> {
        let stream = self.connect().await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(io)?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut req = Request::builder()
            .method(method)
            .uri(format!("/v1{path_and_query}"))
            .header("host", format!("{}:{}", self.host, self.port));
        if let Some(t) = &self.token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let bytes = match body {
            Some(Body::Json(v)) => {
                req = req.header("content-type", "application/json");
                Bytes::from(v.to_string())
            }
            Some(Body::Form(pairs)) => {
                req = req.header("content-type", "application/x-www-form-urlencoded");
                Bytes::from(form_encode(&pairs))
            }
            None => Bytes::new(),
        };
        let req = req.body(Full::new(bytes)).map_err(io)?;
        let resp = tokio::time::timeout(TIMEOUT, sender.send_request(req))
            .await
            .map_err(|_| Error::Io(format!("{}: request timed out", self.host)))?
            .map_err(io)?;
        let status = resp.status().as_u16();
        let body = tokio::time::timeout(TIMEOUT, resp.into_body().collect())
            .await
            .map_err(|_| Error::Io(format!("{}: reply timed out", self.host)))?
            .map_err(io)?
            .to_bytes();
        let text = String::from_utf8_lossy(&body);
        match status {
            200..=299 if text.trim().is_empty() => Ok(Value::Null),
            200..=299 => serde_json::from_str(&text).map_err(|e| Error::Json(e.to_string())),
            401 | 403 => Err(Error::Unauthorized),
            _ => Err(Error::Status(status, text.chars().take(200).collect())),
        }
    }

    pub async fn devices(&self) -> Result<Vec<Value>, Error> {
        match self.request("GET", "/devices", None).await? {
            Value::Array(a) => Ok(a),
            other => Err(Error::Json(format!("expected a device list, got {other}"))),
        }
    }

    /// Set attributes of a device: `{"isOn": true}`.
    pub async fn set(&self, device_id: &str, attributes: Value) -> Result<(), Error> {
        let body = serde_json::json!([{ "attributes": attributes }]);
        self.request(
            "PATCH",
            &format!("/devices/{device_id}"),
            Some(Body::Json(body)),
        )
        .await
        .map(|_| ())
    }

    /// Open the event stream.
    pub async fn events(&self) -> Result<Events, Error> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let scheme = if self.tls.is_some() { "wss" } else { "ws" };
        let mut req = format!("{scheme}://{}:{}/v1", self.host, self.port)
            .into_client_request()
            .map_err(io)?;
        if let Some(t) = &self.token {
            let v = format!("Bearer {t}").parse().map_err(io)?;
            req.headers_mut().insert("authorization", v);
        }
        let stream = self.connect().await?;
        let (ws, _) = tokio::time::timeout(TIMEOUT, tokio_tungstenite::client_async(req, stream))
            .await
            .map_err(|_| Error::Io(format!("{}: event stream timed out", self.host)))?
            .map_err(|e| match e {
                tokio_tungstenite::tungstenite::Error::Http(r) if r.status().as_u16() == 401 => {
                    Error::Unauthorized
                }
                e => io(e),
            })?;
        Ok(Events { ws })
    }
}

pub enum Body {
    Json(Value),
    Form(Vec<(String, String)>),
}

fn form_encode(pairs: &[(String, String)]) -> String {
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                b' ' => "+".into(),
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The hub's event stream: JSON messages such as `deviceStateChanged`.
pub struct Events {
    ws: tokio_tungstenite::WebSocketStream<Box<dyn Stream>>,
}

impl Events {
    /// The next JSON event, or `None` when the stream ends. Pings are answered; a silent
    /// connection is dropped after 90 s so a dead hub is noticed.
    pub async fn next(&mut self) -> Option<Value> {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        loop {
            let msg = match tokio::time::timeout(Duration::from_secs(90), self.ws.next()).await {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(e))) => {
                    tracing::debug!("dirigera: event stream: {e}");
                    return None;
                }
                Ok(None) => return None,
                Err(_) => {
                    // Probe: a live hub answers the ping.
                    if self.ws.send(Message::Ping(Bytes::new())).await.is_err() {
                        return None;
                    }
                    match tokio::time::timeout(Duration::from_secs(10), self.ws.next()).await {
                        Ok(Some(Ok(m))) => m,
                        _ => return None,
                    }
                }
            };
            match msg {
                Message::Text(t) => match serde_json::from_str(t.as_str()) {
                    Ok(v) => return Some(v),
                    Err(e) => tracing::debug!("dirigera: unreadable event: {e}"),
                },
                Message::Close(_) => return None,
                _ => {}
            }
        }
    }
}

/// rustls with *ring*: pure Rust and assembly, no C toolchain needed to cross-compile for a Pi.
/// (*ring* lacks post-quantum key exchange, which the hub does not offer anyway.)
#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub fn hex(fp: &[u8; 32]) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_and_hex() {
        assert_eq!(
            form_encode(&[
                ("a b".into(), "x&y=z".into()),
                ("n".into(), "enbygg".into())
            ]),
            "a+b=x%26y%3Dz&n=enbygg"
        );
        let fp = [0xab; 32];
        assert_eq!(parse_hex(&hex(&fp)), Some(fp));
        assert_eq!(parse_hex("zz"), None);
    }

    /// A TLS server with a self-signed certificate, like the hub's.
    async fn tls_server() -> (u16, [u8; 32]) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let der = cert.cert.der().clone();
        let fp: [u8; 32] = Sha256::digest(der.as_ref()).into();
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let svc = hyper::service::service_fn(|_req| async {
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                            Bytes::from_static(b"[{\"id\":\"1\"}]"),
                        )))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tls), svc)
                        .await;
                });
            }
        });
        (port, fp)
    }

    #[tokio::test]
    async fn certificate_is_pinned() {
        let (port, fp) = tls_server().await;
        let mut hub = Hub::new("127.0.0.1", Some("t".into()), None);
        hub.port = port;
        // Pairing: any certificate, and we learn which.
        assert_eq!(hub.devices().await.unwrap().len(), 1);
        assert_eq!(hub.seen_fingerprint(), Some(fp));
        // Paired: the same certificate works…
        let mut ok = Hub::new("127.0.0.1", Some("t".into()), Some(fp));
        ok.port = port;
        assert!(ok.devices().await.is_ok());
        // …and any other is refused.
        let mut bad = Hub::new("127.0.0.1", Some("t".into()), Some([0; 32]));
        bad.port = port;
        assert!(matches!(
            bad.devices().await,
            Err(Error::CertificateChanged)
        ));
    }
}
