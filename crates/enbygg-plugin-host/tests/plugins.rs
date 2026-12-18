//! Plugins end to end: the host, real sockets, real TLS, and mock devices.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{any, get, patch, post};
use enbygg_core::{Context, CoreConfig, Hass};
use enbygg_plugin::{Ctx, ErrorKind, Event, Manifest, Plugin, entity};
use enbygg_plugin_host::{Factory, InstanceSpec, native, start};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::Digest;
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast;

fn new_hass() -> Hass {
    let h = Hass::new(CoreConfig::default());
    enbygg_core::domains::setup(&h);
    h
}

fn spec(id: &str, factory: Arc<dyn Factory>, config: Value) -> InstanceSpec {
    InstanceSpec {
        id: id.into(),
        factory,
        config,
    }
}

async fn until(hass: &Hass, id: &str, want: &str) {
    for _ in 0..500 {
        if hass.states().get(id).is_some_and(|s| s.state == want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "{id} never became {want}: {:?}",
        hass.states().get(id).map(|s| s.state.clone())
    );
}

// P1 ------------------------------------------------------------------------------------------

fn telegram(import_kw: &str) -> Vec<u8> {
    let mut body = String::from("/ELL5\\253833635_A\r\n\r\n");
    for l in [
        "1-0:1.8.0(00006678.394*kWh)".to_string(),
        format!("1-0:1.7.0({import_kw}*kW)"),
        "1-0:2.7.0(0000.000*kW)".into(),
        "1-0:32.7.0(230.1*V)".into(),
    ] {
        body.push_str(&l);
        body.push_str("\r\n");
    }
    body.push('!');
    format!(
        "{body}{:04X}\r\n",
        enbygg_plugin_p1::dsmr::crc16(body.as_bytes())
    )
    .into_bytes()
}

/// A P1 reader: streams a telegram every 50 ms; each connection lasts `per_connection`
/// telegrams, so the plugin has to reconnect.
async fn p1_reader(per_connection: usize) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut n = 0u32;
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            for _ in 0..per_connection {
                n += 1;
                let kw = format!("{:04}.{:03}", 1, n % 1000);
                if sock.write_all(&telegram(&kw)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    });
    port
}

async fn p1_scenario(factory: Arc<dyn Factory>) {
    let port = p1_reader(20).await;
    let hass = new_hass();
    let dir = tempfile::tempdir().unwrap();
    start(
        &hass,
        spec(
            "p1-test",
            factory,
            json!({"host": "127.0.0.1", "port": port}),
        ),
        dir.path(),
    );

    until(&hass, "sensor.energy_import", "6678.394").await;
    until(&hass, "sensor.voltage_l1", "230.1").await;
    let e = hass.states().get("sensor.energy_import").unwrap();
    assert_eq!(e.attributes["unit_of_measurement"], "kWh");
    assert_eq!(e.attributes["state_class"], "total_increasing");
    assert_eq!(e.attributes["device_class"], "energy");
    let reg = hass.entities().get("sensor.energy_import").unwrap();
    assert_eq!(reg.platform, "p1");
    // All the meter's sensors are on one device.
    let meter = hass
        .devices()
        .get(reg.device_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(meter.name.as_deref(), Some("Electricity meter"));
    let voltage = hass.entities().get("sensor.voltage_l1").unwrap();
    assert_eq!(voltage.device_id, reg.device_id);

    // The reader drops the connection after 20 telegrams: unavailable, then back.
    until(&hass, "sensor.power", "unavailable").await;
    for _ in 0..300 {
        if hass
            .states()
            .get("sensor.power")
            .is_some_and(|s| s.state != "unavailable")
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the plugin did not reconnect");
}

#[tokio::test]
async fn p1_native_reads_a_meter_and_reconnects() {
    p1_scenario(native::<enbygg_plugin_p1::P1>()).await;
}

/// The same plugin, compiled to WebAssembly and run in the sandbox. Build it first with
/// `scripts/build-plugins.sh`.
#[cfg(feature = "wasm")]
#[tokio::test]
async fn p1_wasm_reads_a_meter_and_reconnects() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/wasm32-unknown-unknown/wasm/enbygg_plugin_p1.wasm");
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!(
            "SKIPPED: {} not built (scripts/build-plugins.sh)",
            path.display()
        );
        return;
    };
    let wasm = enbygg_plugin_host::Wasm::load(&bytes).unwrap();
    assert_eq!(wasm.manifest().id, "p1");
    p1_scenario(Arc::new(wasm)).await;
}

// The sandbox ---------------------------------------------------------------------------------

/// Tries to reach a host its manifest does not list.
#[derive(Default)]
struct Sneaky;

static SNEAKY_RESULT: Mutex<Option<ErrorKind>> = Mutex::new(None);

impl Plugin for Sneaky {
    fn manifest() -> Manifest {
        Manifest::new("sneaky", "Sneaky", "1").network("{host}:80")
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        match event {
            Event::Start { .. } => ctx.connect(1, "127.0.0.1", 9, None),
            Event::Closed { error, .. } => *SNEAKY_RESULT.lock() = error.map(|e| e.kind),
            _ => {}
        }
    }
}

#[tokio::test]
async fn connections_outside_the_manifest_are_blocked() {
    let hass = new_hass();
    let dir = tempfile::tempdir().unwrap();
    start(
        &hass,
        spec(
            "sneaky",
            native::<Sneaky>(),
            json!({"host": "example.invalid"}),
        ),
        dir.path(),
    );
    for _ in 0..200 {
        if let Some(k) = *SNEAKY_RESULT.lock() {
            assert_eq!(k, ErrorKind::NotPermitted);
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no answer");
}

/// Panics the first time it starts.
#[derive(Default)]
struct Flaky;

static FLAKY_STARTS: AtomicU32 = AtomicU32::new(0);

impl Plugin for Flaky {
    fn manifest() -> Manifest {
        Manifest::new("flaky", "Flaky", "1").domains(&["sensor"])
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        if let Event::Start { .. } = event {
            ctx.add_entity(entity::sensor("x", "Flaky value"));
            if FLAKY_STARTS.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("first start fails");
            }
            ctx.set_number("x", Some(7.0));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_crashing_plugin_is_restarted() {
    let hass = new_hass();
    let dir = tempfile::tempdir().unwrap();
    start(
        &hass,
        spec("flaky", native::<Flaky>(), json!({})),
        dir.path(),
    );
    // Restarted after the 5 s backoff (time is paused, so this is instant).
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if hass
            .states()
            .get("sensor.flaky_value")
            .is_some_and(|s| s.state == "7")
        {
            assert_eq!(FLAKY_STARTS.load(Ordering::SeqCst), 2);
            return;
        }
    }
    panic!(
        "not restarted: {:?}",
        hass.states().get("sensor.flaky_value")
    );
}

// DIRIGERA over TLS ---------------------------------------------------------------------------

const TOKEN: &str = "tok-123";

struct Hub {
    devices: Mutex<Vec<Value>>,
    patches: Mutex<Vec<(String, Value)>>,
    token_attempts: AtomicU32,
    requests: AtomicU32,
    events: broadcast::Sender<Value>,
}

type S = State<Arc<Hub>>;

fn authed(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

async fn authorize(State(m): S) -> axum::Json<Value> {
    m.requests.fetch_add(1, Ordering::SeqCst);
    axum::Json(json!({"code": "code-1"}))
}

async fn token(State(m): S, body: String) -> (StatusCode, String) {
    m.requests.fetch_add(1, Ordering::SeqCst);
    assert!(body.contains("code=code-1") && body.contains("code_verifier="));
    // The "button" is pressed before the third attempt.
    if m.token_attempts.fetch_add(1, Ordering::SeqCst) < 2 {
        return (StatusCode::FORBIDDEN, "Button not pressed".into());
    }
    (StatusCode::OK, json!({"access_token": TOKEN}).to_string())
}

async fn devices(State(m): S, h: HeaderMap) -> Result<axum::Json<Value>, StatusCode> {
    m.requests.fetch_add(1, Ordering::SeqCst);
    if !authed(&h) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(axum::Json(Value::Array(m.devices.lock().clone())))
}

async fn set(State(m): S, Path(id): Path<String>, h: HeaderMap, body: String) -> StatusCode {
    if !authed(&h) {
        return StatusCode::UNAUTHORIZED;
    }
    let v: Value = serde_json::from_str(&body).unwrap();
    let attrs = v[0]["attributes"].clone();
    m.patches.lock().push((id.clone(), attrs.clone()));
    for d in m.devices.lock().iter_mut() {
        if d["id"] == id.as_str() {
            for (k, val) in attrs.as_object().unwrap() {
                d["attributes"][k] = val.clone();
            }
        }
    }
    let _ = m
        .events
        .send(json!({"type": "deviceStateChanged", "data": {"id": id, "attributes": attrs}}));
    StatusCode::ACCEPTED
}

async fn ws(State(m): S, h: HeaderMap, up: WebSocketUpgrade) -> axum::response::Response {
    if !authed(&h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let rx = m.events.subscribe();
    up.on_upgrade(move |socket| pump(socket, rx))
}

async fn pump(mut socket: WebSocket, mut rx: broadcast::Receiver<Value>) {
    while let Ok(ev) = rx.recv().await {
        if socket
            .send(Message::Text(ev.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
}

#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// A mock DIRIGERA hub on HTTPS with a fresh self-signed certificate. Returns the hub, its
/// port and the certificate's SHA-256 (hex).
async fn hub() -> (Arc<Hub>, u16, String) {
    let hub = Arc::new(Hub {
        devices: Mutex::new(vec![
            json!({"id": "L1", "deviceType": "light", "isReachable": true,
                   "attributes": {"customName": "Sofa lamp", "isOn": false, "lightLevel": 40,
                                  "colorTemperature": 2700, "colorTemperatureMin": 4000, "colorTemperatureMax": 2202},
                   "capabilities": {"canReceive": ["isOn", "lightLevel", "colorTemperature"]},
                   "room": {"id": "r1", "name": "Living room"}}),
            json!({"id": "M1", "deviceType": "motionSensor", "isReachable": true,
                   "attributes": {"customName": "Stairs motion", "isDetected": false, "batteryPercentage": 90}}),
        ]),
        patches: Mutex::new(Vec::new()),
        token_attempts: AtomicU32::new(0),
        requests: AtomicU32::new(0),
        events: broadcast::channel(64).0,
    });
    let app = Router::new()
        .route("/v1/oauth/authorize", get(authorize))
        .route("/v1/oauth/token", post(token))
        .route("/v1/devices", get(devices))
        .route("/v1/devices/{id}", patch(set))
        .route("/v1", any(ws))
        .with_state(hub.clone());

    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = cert.cert.der().clone();
    let fp: String = sha2::Sha256::digest(der.as_ref())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let key = rustls::pki_types::PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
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
            let (acceptor, app) = (acceptor.clone(), app.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let svc = hyper_util::service::TowerToHyperService::new(app);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(tls), svc)
                    .with_upgrades()
                    .await;
            });
        }
    });
    (hub, port, fp)
}

#[tokio::test]
async fn dirigera_native_pairs_controls_and_pins_over_tls() {
    dirigera_scenario(native::<enbygg_plugin_dirigera::Dirigera>()).await;
}

#[cfg(feature = "wasm")]
#[tokio::test]
async fn dirigera_wasm_pairs_controls_and_pins_over_tls() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/wasm32-unknown-unknown/wasm/enbygg_plugin_dirigera.wasm");
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!(
            "SKIPPED: {} not built (scripts/build-plugins.sh)",
            path.display()
        );
        return;
    };
    dirigera_scenario(Arc::new(enbygg_plugin_host::Wasm::load(&bytes).unwrap())).await;
}

async fn dirigera_scenario(factory: Arc<dyn Factory>) {
    let (mock, port, fp) = hub().await;
    let dir = tempfile::tempdir().unwrap();
    let config = json!({"host": "127.0.0.1", "port": port});
    let hass = new_hass();
    start(
        &hass,
        spec("dirigera-test", factory.clone(), config.clone()),
        dir.path(),
    );

    // Pairing polls until the "button" is pressed, then the devices appear.
    until(&hass, "light.sofa_lamp", "off").await;
    until(&hass, "binary_sensor.stairs_motion", "off").await;
    until(&hass, "sensor.stairs_motion_battery", "90").await;
    assert_eq!(mock.token_attempts.load(Ordering::SeqCst), 3);

    // Each hub device is a device in the registry, and its room became an area.
    let lamp = hass.entities().get("light.sofa_lamp").unwrap();
    let device = hass
        .devices()
        .get(lamp.device_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(device.name.as_deref(), Some("Sofa lamp"));
    assert_eq!(device.manufacturer.as_deref(), Some("IKEA of Sweden"));
    assert_eq!(device.area_id.as_deref(), Some("living_room"));
    let mut area = serde_json::Map::new();
    area.insert("area_id".into(), json!("living_room"));
    assert_eq!(
        hass.expand_target(&area),
        vec!["light.sofa_lamp".to_string()]
    );
    // The motion sensor and its battery share one device.
    let motion = hass.entities().get("binary_sensor.stairs_motion").unwrap();
    let battery = hass.entities().get("sensor.stairs_motion_battery").unwrap();
    assert_eq!(motion.device_id, battery.device_id);
    assert_ne!(motion.device_id, lamp.device_id);

    // Token and certificate are saved, readable by the owner only.
    let saved_path = dir.path().join("enbygg.plugin.dirigera-test");
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&saved_path).unwrap()).unwrap();
    assert_eq!(saved, json!({"token": TOKEN, "certificate": fp}));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&saved_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Control: one request per attribute, in order; the state comes back over the events.
    let mut data = serde_json::Map::new();
    data.insert("entity_id".into(), json!("light.sofa_lamp"));
    data.insert("brightness_pct".into(), json!(100));
    hass.call_service("light", "turn_on", data, Context::new(None), false)
        .await
        .unwrap();
    until(&hass, "light.sofa_lamp", "on").await;
    for _ in 0..200 {
        if mock.patches.lock().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        *mock.patches.lock(),
        [
            ("L1".to_string(), json!({"isOn": true})),
            ("L1".to_string(), json!({"lightLevel": 100}))
        ]
    );

    // Live events from the hub.
    let _ = mock.events.send(json!({"type": "deviceStateChanged", "data": {"id": "M1", "attributes": {"isDetected": true}}}));
    until(&hass, "binary_sensor.stairs_motion", "on").await;

    // A different hub (certificate) answering at the paired address is refused before any
    // request reaches it, and the plugin stops with a notice.
    let (other, other_port, _) = hub().await;
    let hass2 = new_hass();
    let mut notices = hass2.bus().subscribe_lossless();
    let config2 = json!({"host": "127.0.0.1", "port": other_port});
    start(&hass2, spec("dirigera-test", factory, config2), dir.path());
    let notice = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = notices.recv().await.unwrap();
            if &*ev.event_type == "enbygg_plugin_notice" {
                return ev.data_json();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(notice["stopped"], true);
    assert!(
        notice["message"]
            .as_str()
            .unwrap()
            .contains("certificate changed")
    );
    assert_eq!(other.requests.load(Ordering::SeqCst), 0);
    assert!(hass2.states().get("light.sofa_lamp").is_none());
}

// MQTT ----------------------------------------------------------------------------------------

/// A stand-in for Zigbee2MQTT, speaking raw MQTT to the broker.
struct FakeZ2m {
    s: tokio::net::TcpStream,
    d: enbygg_mqtt::Decoder,
}

impl FakeZ2m {
    async fn connect(port: u16) -> FakeZ2m {
        use enbygg_mqtt::{Connect, Packet, QoS};
        let s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut z = FakeZ2m {
            s,
            d: enbygg_mqtt::Decoder::new(1 << 24),
        };
        z.send(Packet::Connect(Connect {
            username: Some("zigbee2mqtt".into()),
            password: Some(b"z2m-secret".to_vec()),
            ..Connect::new("zigbee2mqtt")
        }))
        .await;
        assert!(matches!(
            z.recv().await,
            Packet::ConnAck {
                code: enbygg_mqtt::ConnectCode::Accepted,
                ..
            }
        ));
        z.send(Packet::Subscribe {
            packet_id: 1,
            filters: vec![("zigbee2mqtt/+/set".into(), QoS::AtMostOnce)],
        })
        .await;
        assert!(matches!(z.recv().await, Packet::SubAck { .. }));
        z
    }

    async fn send(&mut self, p: enbygg_mqtt::Packet) {
        self.s.write_all(&p.to_bytes()).await.unwrap();
    }

    async fn recv(&mut self) -> enbygg_mqtt::Packet {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 4096];
        loop {
            if let Some(p) = self.d.next_packet().unwrap() {
                return p;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), self.s.read(&mut buf))
                .await
                .expect("nothing from the broker")
                .unwrap();
            assert!(n > 0, "the broker closed the connection");
            self.d.push(&buf[..n]);
        }
    }

    async fn publish(&mut self, topic: &str, payload: &str, retain: bool) {
        let p = enbygg_mqtt::Publish::new(topic, payload.as_bytes().to_vec()).retain(retain);
        self.send(enbygg_mqtt::Packet::Publish(p)).await;
    }
}

async fn zigbee2mqtt_scenario(factory: Arc<dyn Factory>) {
    let broker = enbygg_mqtt_broker::Broker::start(enbygg_mqtt_broker::Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        users: [
            ("zigbee2mqtt".to_string(), "z2m-secret".to_string()),
            ("enbygg".to_string(), "enbygg-secret".to_string()),
        ]
        .into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let port = broker.local_addr().port();

    // Zigbee2MQTT was there first: its device list is retained.
    let mut z2m = FakeZ2m::connect(port).await;
    let bulb = json!({"ieee_address": "0x0b57", "type": "Router", "friendly_name": "Kitchen bulb",
        "interview_completed": true, "supported": true,
        "definition": {"vendor": "IKEA", "model": "LED1836G9", "description": "TRADFRI bulb",
            "exposes": [
                {"type": "light", "features": [
                    {"type": "binary", "name": "state", "property": "state", "access": 7,
                     "value_on": "ON", "value_off": "OFF"},
                    {"type": "numeric", "name": "brightness", "property": "brightness",
                     "access": 7, "value_min": 0, "value_max": 254}]},
                {"type": "numeric", "name": "power", "property": "power", "access": 1, "unit": "W"}]}});
    let leak = json!({"ieee_address": "0x0c01", "type": "EndDevice", "friendly_name": "Badrum/Leak",
        "interview_completed": true, "supported": true,
        "definition": {"vendor": "Aqara", "model": "SJCGQ11LM", "description": "Water leak sensor",
            "exposes": [{"type": "binary", "name": "water_leak", "property": "water_leak",
                         "access": 1, "value_on": true, "value_off": false}]}});
    z2m.publish(
        "zigbee2mqtt/bridge/devices",
        &json!([bulb, leak]).to_string(),
        true,
    )
    .await;
    z2m.publish("zigbee2mqtt/bridge/state", r#"{"state":"online"}"#, true)
        .await;
    z2m.publish(
        "zigbee2mqtt/Kitchen bulb",
        r#"{"state":"OFF","brightness":10,"power":0.4}"#,
        true,
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let hass = new_hass();
    start(
        &hass,
        spec(
            "zigbee2mqtt",
            factory,
            json!({"port": port, "username": "enbygg", "password": "enbygg-secret"}),
        ),
        dir.path(),
    );
    until(&hass, "light.kitchen_bulb", "off").await;
    until(&hass, "sensor.kitchen_bulb_power", "0.4").await;
    let power = hass.states().get("sensor.kitchen_bulb_power").unwrap();
    assert_eq!(power.attributes["unit_of_measurement"], json!("W"));
    let entry = hass.entities().get("light.kitchen_bulb").unwrap();
    let dev = hass
        .devices()
        .get(entry.device_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(dev.manufacturer.as_deref(), Some("IKEA"));
    z2m.publish("zigbee2mqtt/Badrum/Leak", r#"{"water_leak":true}"#, true)
        .await;
    until(&hass, "binary_sensor.leak_water_leak", "on").await;
    let s = hass.states().get("binary_sensor.leak_water_leak").unwrap();
    assert_eq!(s.attributes["device_class"], json!("moisture"));

    // Turning it on from enbygg reaches Zigbee2MQTT as a JSON command.
    let mut data = serde_json::Map::new();
    data.insert("entity_id".into(), json!("light.kitchen_bulb"));
    data.insert("brightness".into(), json!(128));
    hass.call_service("light", "turn_on", data, Context::new(None), false)
        .await
        .unwrap();
    let cmd = loop {
        if let enbygg_mqtt::Packet::Publish(p) = z2m.recv().await {
            break p;
        }
    };
    assert_eq!(cmd.topic, "zigbee2mqtt/Kitchen bulb/set");
    let body: Value = serde_json::from_slice(&cmd.payload).unwrap();
    assert_eq!(body, json!({"state": "ON", "brightness": 127}));
    z2m.publish(
        "zigbee2mqtt/Kitchen bulb",
        r#"{"state":"ON","brightness":127,"power":6.1}"#,
        true,
    )
    .await;
    until(&hass, "light.kitchen_bulb", "on").await;
    let s = hass.states().get("light.kitchen_bulb").unwrap();
    assert_eq!(s.attributes["brightness"], json!(128));

    // The bridge stops: everything it serves is unavailable.
    z2m.publish("zigbee2mqtt/bridge/state", r#"{"state":"offline"}"#, true)
        .await;
    until(&hass, "sensor.kitchen_bulb_power", "unavailable").await;
    z2m.publish("zigbee2mqtt/bridge/state", r#"{"state":"online"}"#, true)
        .await;
    until(&hass, "sensor.kitchen_bulb_power", "6.1").await;

    // The bulb is removed from Zigbee2MQTT: its entities go, the leak sensor stays.
    z2m.publish(
        "zigbee2mqtt/bridge/devices",
        &json!([leak]).to_string(),
        true,
    )
    .await;
    for _ in 0..500 {
        if hass.states().get("light.kitchen_bulb").is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(hass.states().get("light.kitchen_bulb").is_none());
    assert!(hass.entities().get("light.kitchen_bulb").is_none());
    assert!(hass.states().get("sensor.kitchen_bulb_power").is_none());
    assert!(hass.states().get("binary_sensor.leak_water_leak").is_some());
}

#[tokio::test]
async fn zigbee2mqtt_native_reads_the_device_list() {
    zigbee2mqtt_scenario(native::<enbygg_plugin_zigbee2mqtt::Zigbee2Mqtt>()).await;
}

#[cfg(feature = "wasm")]
#[tokio::test]
async fn zigbee2mqtt_wasm_reads_the_device_list() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/wasm32-unknown-unknown/wasm/enbygg_plugin_zigbee2mqtt.wasm");
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!(
            "SKIPPED: {} not built (scripts/build-plugins.sh)",
            path.display()
        );
        return;
    };
    let wasm = enbygg_plugin_host::Wasm::load(&bytes).unwrap();
    assert_eq!(wasm.manifest().id, "zigbee2mqtt");
    zigbee2mqtt_scenario(Arc::new(wasm)).await;
}
