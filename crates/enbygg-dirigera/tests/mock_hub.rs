//! The integration against a mock hub that speaks the DIRIGERA API (over plain HTTP: TLS and
//! certificate pinning are tested in `client.rs`).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{any, get, patch, post};
use enbygg_core::{Context, CoreConfig, Hass};
use enbygg_dirigera::{Hub, pair};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::broadcast;

const TOKEN: &str = "tok-123";

struct Mock {
    devices: Mutex<Vec<Value>>,
    patches: Mutex<Vec<(String, Value)>>,
    token_attempts: Mutex<u32>,
    events: broadcast::Sender<Value>,
}

type S = State<Arc<Mock>>;

fn authed(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

async fn authorize() -> axum::Json<Value> {
    axum::Json(json!({"code": "code-1"}))
}

async fn token(State(m): S, body: String) -> (StatusCode, String) {
    assert!(body.contains("code=code-1") && body.contains("grant_type=authorization_code"));
    assert!(body.contains("code_verifier="));
    let mut n = m.token_attempts.lock();
    *n += 1;
    // The "button" is pressed before the third attempt.
    if *n < 3 {
        return (StatusCode::FORBIDDEN, "Button not pressed".into());
    }
    (StatusCode::OK, json!({"access_token": TOKEN}).to_string())
}

async fn devices(State(m): S, h: HeaderMap) -> Result<axum::Json<Value>, StatusCode> {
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
    // Like the hub: apply, then announce the change on the event stream.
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
        return StatusCode::UNAUTHORIZED.into_response_();
    }
    let rx = m.events.subscribe();
    up.on_upgrade(move |socket| pump(socket, rx))
}

trait IntoResp {
    fn into_response_(self) -> axum::response::Response;
}
impl IntoResp for StatusCode {
    fn into_response_(self) -> axum::response::Response {
        axum::response::IntoResponse::into_response(self)
    }
}

async fn pump(mut socket: WebSocket, mut rx: broadcast::Receiver<Value>) {
    while let Ok(ev) = rx.recv().await {
        if ev["type"] == "_close" {
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
        if socket
            .send(Message::Text(ev.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn start_mock() -> (Arc<Mock>, u16) {
    let mock = Arc::new(Mock {
        devices: Mutex::new(vec![
            json!({"id": "L1", "deviceType": "light", "isReachable": true,
                   "attributes": {"customName": "Sofa lamp", "isOn": false, "lightLevel": 40,
                                  "colorTemperature": 2700, "colorTemperatureMin": 4000, "colorTemperatureMax": 2202},
                   "capabilities": {"canReceive": ["isOn", "lightLevel", "colorTemperature"]}}),
            json!({"id": "P1", "deviceType": "outlet", "isReachable": true,
                   "attributes": {"customName": "Kettle", "isOn": false, "currentActivePower": 0.0}}),
            json!({"id": "M1", "deviceType": "motionSensor", "isReachable": true,
                   "attributes": {"customName": "Stairs motion", "isDetected": false, "batteryPercentage": 90}}),
            json!({"id": "E1", "deviceType": "environmentSensor", "isReachable": true,
                   "attributes": {"customName": "Bedroom air", "currentTemperature": 20.4, "currentRH": 38}}),
        ]),
        patches: Mutex::new(Vec::new()),
        token_attempts: Mutex::new(0),
        events: broadcast::channel(64).0,
    });
    let app = Router::new()
        .route("/v1/oauth/authorize", get(authorize))
        .route("/v1/oauth/token", post(token))
        .route("/v1/devices", get(devices))
        .route("/v1/devices/{id}", patch(set))
        .route("/v1", any(ws))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (mock, port)
}

/// A change on the hub itself (someone used the IKEA app or a remote): stored and announced.
fn hub_change(m: &Mock, id: &str, change: Value) {
    for d in m.devices.lock().iter_mut() {
        if d["id"] == id {
            if let Some(a) = change.get("attributes").and_then(Value::as_object) {
                for (k, v) in a {
                    d["attributes"][k] = v.clone();
                }
            }
            if let Some(r) = change.get("isReachable") {
                d["isReachable"] = r.clone();
            }
        }
    }
    let mut data = change;
    data["id"] = json!(id);
    let _ = m
        .events
        .send(json!({"type": "deviceStateChanged", "data": data}));
}

async fn until(hass: &Hass, id: &str, want: &str) {
    for _ in 0..200 {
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

#[tokio::test]
async fn pairing_waits_for_the_button() {
    let (mock, port) = start_mock().await;
    let mut asked = false;
    let creds = pair::pair_with(
        Hub::plain_for_tests("127.0.0.1", port, None),
        "enbygg",
        Duration::from_secs(10),
        || asked = true,
    )
    .await
    .unwrap();
    assert!(asked);
    assert_eq!(creds.token, TOKEN);
    assert_eq!(*mock.token_attempts.lock(), 3);
}

#[tokio::test]
async fn devices_control_and_live_events() {
    let (mock, port) = start_mock().await;
    let hass = Hass::new(CoreConfig::default());
    enbygg_core::domains::setup(&hass);
    let hub = Hub::plain_for_tests("127.0.0.1", port, Some(TOKEN.into()));
    tokio::spawn(enbygg_dirigera::run(hass.clone(), hub));

    // Every device became typed entities, named as in the IKEA app.
    until(&hass, "light.sofa_lamp", "off").await;
    until(&hass, "switch.kettle", "off").await;
    until(&hass, "binary_sensor.stairs_motion", "off").await;
    until(&hass, "sensor.bedroom_air_temperature", "20.4").await;
    until(&hass, "sensor.stairs_motion_battery", "90").await;
    until(&hass, "sensor.kettle_power", "0.0").await;
    let light = hass.states().get("light.sofa_lamp").unwrap();
    assert_eq!(light.attributes["min_color_temp_kelvin"], 2202);

    // Controlling a light: one request per attribute; the state comes back over the events.
    let mut data = serde_json::Map::new();
    data.insert("entity_id".into(), json!("light.sofa_lamp"));
    data.insert("brightness_pct".into(), json!(60));
    hass.call_service("light", "turn_on", data, Context::new(None), false)
        .await
        .unwrap();
    until(&hass, "light.sofa_lamp", "on").await;
    assert_eq!(
        *mock.patches.lock(),
        [
            ("L1".to_string(), json!({"isOn": true})),
            ("L1".to_string(), json!({"lightLevel": 60}))
        ]
    );
    for _ in 0..100 {
        if hass
            .states()
            .get("light.sofa_lamp")
            .unwrap()
            .attributes
            .get("brightness")
            == Some(&json!(153))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        hass.states().get("light.sofa_lamp").unwrap().attributes["brightness"],
        153
    );

    // A sensor event from the hub.
    hub_change(&mock, "M1", json!({"attributes": {"isDetected": true}}));
    until(&hass, "binary_sensor.stairs_motion", "on").await;

    // A device that drops off the network.
    hub_change(&mock, "P1", json!({"isReachable": false}));
    until(&hass, "switch.kettle", "unavailable").await;

    // The hub closes the stream: everything is unavailable, then comes back on reconnect.
    let _ = mock.events.send(json!({"type": "_close"}));
    until(&hass, "light.sofa_lamp", "unavailable").await;
    until(&hass, "light.sofa_lamp", "on").await;
    until(&hass, "binary_sensor.stairs_motion", "on").await;
    until(&hass, "switch.kettle", "unavailable").await;
}

#[tokio::test]
async fn a_refused_token_stops_and_says_so() {
    let (_mock, port) = start_mock().await;
    let hass = Hass::new(CoreConfig::default());
    let hub = Hub::plain_for_tests("127.0.0.1", port, Some("wrong".into()));
    // `run` returns instead of retrying forever.
    tokio::time::timeout(Duration::from_secs(5), enbygg_dirigera::run(hass, hub))
        .await
        .expect("run gives up on a refused token");
}
