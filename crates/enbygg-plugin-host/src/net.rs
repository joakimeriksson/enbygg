//! The network a plugin gets: TCP, HTTP and WebSocket, with TLS whose certificate is pinned
//! by SHA-256 (trust on first use for self-signed LAN devices) or, for public servers, checked
//! against the public certificate authorities. Every call has a timeout, and replies are
//! size-limited.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use enbygg_plugin::{ErrorKind, HttpRequest, NetError, Response, Tls};
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

pub const TIMEOUT: Duration = Duration::from_secs(15);
/// Largest HTTP reply body handed to a plugin.
pub const MAX_BODY: usize = 4 * 1024 * 1024;
/// Largest WebSocket message handed to a plugin.
pub const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const MISMATCH: &str = "pinned certificate mismatch";

pub fn err(kind: ErrorKind, message: impl Into<String>) -> NetError {
    NetError::new(kind, message)
}

fn io(e: impl std::fmt::Display) -> NetError {
    err(ErrorKind::Io, e.to_string())
}

#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Accepts exactly one certificate (by SHA-256 of its DER), or any when no pin is given,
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
            Some(e) if e != fp => Err(rustls::Error::General(MISMATCH.into())),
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

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Stream for T {}

/// Connect to `host:port`, with TLS when `tls` is given. Returns the stream and, for TLS, the
/// certificate's fingerprint (hex).
pub async fn open(
    host: &str,
    port: u16,
    tls: Option<&Tls>,
) -> Result<(Box<dyn Stream>, Option<String>), NetError> {
    let tcp = tokio::time::timeout(TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| {
            err(
                ErrorKind::Timeout,
                format!("{host}:{port}: connection timed out"),
            )
        })?
        .map_err(|e| io(format!("{host}:{port}: {e}")))?;
    let _ = tcp.set_nodelay(true);
    let Some(tls) = tls else {
        return Ok((Box::new(tcp), None));
    };
    if tls.public {
        return open_public(host, port, tcp).await;
    }
    let expected = match &tls.pin {
        Some(p) => Some(parse_hex(p).ok_or_else(|| {
            err(
                ErrorKind::Io,
                format!("certificate pin is not a SHA-256 in hex: {p}"),
            )
        })?),
        None => None,
    };
    let verifier = Arc::new(Pinned {
        expected,
        seen: Mutex::new(None),
        provider: Arc::new(provider()),
    });
    let config = rustls::ClientConfig::builder_with_provider(verifier.provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(io)?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_string()).map_err(io)?;
    let stream = tokio::time::timeout(
        TIMEOUT,
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| err(ErrorKind::Timeout, format!("{host}:{port}: TLS timed out")))?
    .map_err(|e| {
        if e.to_string().contains(MISMATCH) {
            err(
                ErrorKind::CertificateMismatch,
                format!("{host}:{port}: the server's certificate is not the pinned one"),
            )
        } else {
            io(format!("{host}:{port}: TLS: {e}"))
        }
    })?;
    let seen = *verifier.seen.lock();
    Ok((Box::new(stream), seen.map(|f| hex(&f))))
}

/// TLS to a public server: the certificate must chain to a public certificate authority and
/// name `host`, as in a browser.
async fn open_public(
    host: &str,
    port: u16,
    tcp: TcpStream,
) -> Result<(Box<dyn Stream>, Option<String>), NetError> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .map_err(io)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_string()).map_err(io)?;
    let stream = tokio::time::timeout(
        TIMEOUT,
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| err(ErrorKind::Timeout, format!("{host}:{port}: TLS timed out")))?
    .map_err(|e| {
        let text = e.to_string();
        if text.contains("certificate") || text.contains("Certificate") {
            err(
                ErrorKind::CertificateMismatch,
                format!("{host}:{port}: the server's certificate is not valid: {text}"),
            )
        } else {
            io(format!("{host}:{port}: TLS: {text}"))
        }
    })?;
    Ok((Box::new(stream), None))
}

/// Scheme, host, port and path of an `http(s)://` or `ws(s)://` URL.
pub struct Target {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn target(url: &str) -> Result<Target, NetError> {
    let uri: hyper::Uri = url
        .parse()
        .map_err(|e| err(ErrorKind::Io, format!("bad URL {url}: {e}")))?;
    let secure = match uri.scheme_str() {
        Some("https" | "wss") => true,
        Some("http" | "ws") => false,
        _ => return Err(err(ErrorKind::Io, format!("unsupported URL {url}"))),
    };
    let host = uri
        .host()
        .ok_or_else(|| err(ErrorKind::Io, format!("no host in {url}")))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let path = uri
        .path_and_query()
        .map_or("/".to_string(), |p| p.as_str().to_string());
    Ok(Target {
        secure,
        host,
        port,
        path,
    })
}

fn tls_for(t: &Target, tls: Option<&Tls>) -> Result<Option<Tls>, NetError> {
    match (t.secure, tls) {
        (false, _) => Ok(None),
        (true, Some(tls)) => Ok(Some(tls.clone())),
        (true, None) => Err(err(
            ErrorKind::NotPermitted,
            "https and wss need certificate pinning (`tls`); public CAs are not supported yet",
        )),
    }
}

/// One HTTP request on a fresh connection.
pub async fn http(req: HttpRequest) -> Result<Response, NetError> {
    let t = target(&req.url)?;
    let tls = tls_for(&t, req.tls.as_ref())?;
    let (stream, certificate) = open(&t.host, t.port, tls.as_ref()).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(io)?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method(req.method.as_str())
        .uri(&t.path)
        .header("host", format!("{}:{}", t.host, t.port));
    for (k, v) in &req.headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    let body = Bytes::from(req.body.unwrap_or_default());
    let request = builder.body(Full::new(body)).map_err(io)?;
    let resp = tokio::time::timeout(TIMEOUT, sender.send_request(request))
        .await
        .map_err(|_| err(ErrorKind::Timeout, format!("{}: request timed out", t.host)))?
        .map_err(io)?;
    let status = resp.status().as_u16();
    let body = tokio::time::timeout(TIMEOUT, Limited::new(resp.into_body(), MAX_BODY).collect())
        .await
        .map_err(|_| err(ErrorKind::Timeout, format!("{}: reply timed out", t.host)))?
        .map_err(|e| io(format!("{}: reply: {e}", t.host)))?
        .to_bytes();
    Ok(Response {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
        certificate,
    })
}

pub type WebSocket = tokio_tungstenite::WebSocketStream<Box<dyn Stream>>;

/// Open a WebSocket.
pub async fn websocket(
    url: &str,
    headers: &[(String, String)],
    tls: Option<&Tls>,
) -> Result<(WebSocket, Option<String>), NetError> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
    let t = target(url)?;
    let tls = tls_for(&t, tls)?;
    let mut request = url.into_client_request().map_err(io)?;
    for (k, v) in headers {
        let name: hyper::header::HeaderName = k.parse().map_err(io)?;
        request.headers_mut().insert(name, v.parse().map_err(io)?);
    }
    let (stream, certificate) = open(&t.host, t.port, tls.as_ref()).await?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let (ws, _) = tokio::time::timeout(
        TIMEOUT,
        tokio_tungstenite::client_async_with_config(request, stream, Some(config)),
    )
    .await
    .map_err(|_| {
        err(
            ErrorKind::Timeout,
            format!("{}: WebSocket timed out", t.host),
        )
    })?
    .map_err(|e| match e {
        tokio_tungstenite::tungstenite::Error::Http(r) => {
            let status = r.status().as_u16();
            let mut e = err(
                ErrorKind::Io,
                format!("{}: WebSocket refused with HTTP {status}", t.host),
            );
            e.status = Some(status);
            e
        }
        e => io(format!("{}: {e}", t.host)),
    })?;
    Ok((ws, certificate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let fp = [0xab; 32];
        assert_eq!(parse_hex(&hex(&fp)), Some(fp));
        assert_eq!(parse_hex("abc"), None);
    }

    #[test]
    fn targets() {
        let t = target("wss://10.0.0.5:8443/v1")
            .ok()
            .map(|t| (t.secure, t.host, t.port, t.path));
        assert_eq!(t, Some((true, "10.0.0.5".into(), 8443, "/v1".into())));
        let t = target("http://hub/a?b=c").ok().map(|t| (t.port, t.path));
        assert_eq!(t, Some((80, "/a?b=c".into())));
        assert!(target("ftp://x").is_err());
    }
}

/// TLS to public servers. These reach the internet, so they are ignored by default:
/// `cargo test -p enbygg-plugin-host -- --ignored`.
#[cfg(test)]
mod public_tls {
    use super::*;

    #[tokio::test]
    #[ignore = "reaches the internet"]
    async fn a_public_server_with_a_valid_certificate_works() {
        let r = http(HttpRequest::new("GET", "https://ntfy.sh/v1/health").tls(Tls::public()))
            .await
            .expect("ntfy.sh answers");
        assert_eq!(r.status, 200);
    }

    #[tokio::test]
    #[ignore = "reaches the internet"]
    async fn a_self_signed_certificate_is_refused() {
        let e = http(HttpRequest::new("GET", "https://self-signed.badssl.com/").tls(Tls::public()))
            .await
            .expect_err("must not be trusted");
        assert_eq!(e.kind, ErrorKind::CertificateMismatch, "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "reaches the internet"]
    async fn a_certificate_for_another_name_is_refused() {
        let e = http(HttpRequest::new("GET", "https://wrong.host.badssl.com/").tls(Tls::public()))
            .await
            .expect_err("must not be trusted");
        assert_eq!(e.kind, ErrorKind::CertificateMismatch, "{}", e.message);
    }
}
