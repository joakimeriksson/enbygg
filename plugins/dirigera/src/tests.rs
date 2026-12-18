#![allow(clippy::unwrap_used)]

use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, EntityState, ErrorKind, Event, Kind, NetError, Response};
use serde_json::{Value, json};

use super::*;

const CERT: &str = "ab12";

fn devices() -> Value {
    json!([
        {"id": "l1", "deviceType": "light", "isReachable": true,
         "attributes": {"customName": "Hallway", "isOn": false, "lightLevel": 50,
                        "colorTemperature": 2700, "colorTemperatureMin": 4000, "colorTemperatureMax": 2202},
         "capabilities": {"canReceive": ["isOn", "lightLevel", "colorTemperature"]}},
        {"id": "o1", "deviceType": "outlet", "isReachable": true,
         "attributes": {"customName": "Coffee", "isOn": true, "currentActivePower": 3.5}},
        {"id": "m1", "deviceType": "motionSensor", "isReachable": true,
         "attributes": {"customName": "Hall motion", "isDetected": false, "batteryPercentage": 80}},
    ])
}

fn ok(body: Value) -> Response {
    Response {
        status: 200,
        body: body.to_string(),
        certificate: Some(CERT.into()),
    }
}

fn status(code: u16) -> Response {
    Response {
        status: code,
        body: String::new(),
        certificate: Some(CERT.into()),
    }
}

/// The last HTTP request the plugin made: (id, method, url, request).
fn last_http(h: &Harness<Dirigera>) -> (u32, enbygg_plugin::HttpRequest) {
    h.actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::Http { request, http } => Some((*request, http.clone())),
            _ => None,
        })
        .unwrap()
}

fn reply(h: &mut Harness<Dirigera>, r: Response) {
    let (id, _) = last_http(h);
    h.send(Event::Response {
        request: id,
        result: Ok(r),
    });
}

/// Paired and connected with the standard device list.
fn running() -> Harness<Dirigera> {
    let mut h = Harness::<Dirigera>::new();
    h.stored = Some(json!({"token": "tok", "certificate": CERT}));
    h.start(json!({"host": "10.0.0.5"}));
    h.send(Event::Connected {
        conn: WS,
        certificate: Some(CERT.into()),
    });
    reply(&mut h, ok(devices()));
    h
}

#[test]
fn pairs_with_a_button_press_and_pins_the_certificate() {
    let mut h = Harness::<Dirigera>::new();
    h.start(json!({"host": "10.0.0.5"}));
    let (_, req) = last_http(&h);
    assert!(
        req.url
            .starts_with("https://10.0.0.5:8443/v1/oauth/authorize?")
    );
    assert_eq!(
        req.tls,
        Some(Tls { pin: None }),
        "first contact: trust on first use"
    );

    reply(&mut h, ok(json!({"code": "c0de"})));
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("press the action button"))
    );
    let (_, req) = last_http(&h);
    assert_eq!(req.url, "https://10.0.0.5:8443/v1/oauth/token");
    assert_eq!(
        req.tls,
        Some(Tls {
            pin: Some(CERT.into())
        }),
        "pinned from here on"
    );
    let body = req.body.unwrap();
    assert!(body.contains("code=c0de") && body.contains("grant_type=authorization_code"));
    let verifier = body.split("code_verifier=").nth(1).unwrap();
    assert_eq!(verifier.len(), 128);

    // Not pressed yet: the hub refuses, the plugin polls every second.
    reply(&mut h, status(403));
    assert_eq!(h.timers.get(&T_POLL_TOKEN), Some(&(h.now_ms + 1_000)));
    h.advance(1_000);
    reply(&mut h, ok(json!({"access_token": "tok"})));

    assert_eq!(h.stored, Some(json!({"token": "tok", "certificate": CERT})));
    let ws = h.actions.iter().rev().find_map(|a| match a {
        Action::WebSocket {
            url, headers, tls, ..
        } => Some((url.clone(), headers.clone(), tls.clone())),
        _ => None,
    });
    assert_eq!(
        ws,
        Some((
            "wss://10.0.0.5:8443/v1".to_string(),
            vec![("authorization".to_string(), "Bearer tok".to_string())],
            Some(Tls {
                pin: Some(CERT.into())
            })
        ))
    );
}

#[test]
fn pairing_window_runs_out_and_starts_again() {
    let mut h = Harness::<Dirigera>::new();
    h.start(json!({"host": "hub"}));
    reply(&mut h, ok(json!({"code": "c"})));
    h.now_ms += PAIR_WINDOW_MS;
    reply(&mut h, status(403));
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("not pressed in time"))
    );
    h.advance(1_000);
    assert!(last_http(&h).1.url.contains("/oauth/authorize"));
}

#[test]
fn devices_become_entities_and_follow_events() {
    let mut h = running();
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("connected, 5 entities"))
    );
    assert_eq!(
        h.entities["l1"].kind,
        Kind::Light {
            brightness: true,
            color_temp_kelvin: Some((2202, 4000))
        }
    );
    assert_eq!(h.entities["o1"].kind, Kind::Switch);
    assert_eq!(h.entities["o1:currentActivePower"].name, "Coffee Power");
    assert!(h.entities["m1:batteryPercentage"].diagnostic);
    assert_eq!(
        h.state("l1"),
        Some(&EntityState::Light {
            on: Some(false),
            brightness: Some(128),
            color_temp_kelvin: Some(2700)
        })
    );
    assert_eq!(h.state("m1"), Some(&EntityState::On { on: Some(false) }));

    h.send(Event::Message {
        conn: WS,
        text: json!({"type": "deviceStateChanged", "data": {"id": "m1", "attributes": {"isDetected": true}}}).to_string(),
    });
    assert_eq!(h.state("m1"), Some(&EntityState::On { on: Some(true) }));

    h.send(Event::Message {
        conn: WS,
        text: json!({"type": "deviceStateChanged", "data": {"id": "o1", "isReachable": false}})
            .to_string(),
    });
    assert_eq!(h.state("o1"), None, "unreachable devices are unavailable");
    assert_eq!(h.state("o1:currentActivePower"), None);

    // A new device: the list is fetched again and only the new one is added.
    h.send(Event::Message {
        conn: WS,
        text: json!({"type": "deviceAdded", "data": {"id": "x"}}).to_string(),
    });
    let mut list = devices();
    list.as_array_mut().unwrap().push(json!({"id": "p2", "deviceType": "outlet", "attributes": {"customName": "Lamp plug", "isOn": false}}));
    let adds = |h: &Harness<Dirigera>| {
        h.actions
            .iter()
            .filter(|a| matches!(a, Action::AddEntity { .. }))
            .count()
    };
    let before = adds(&h);
    reply(&mut h, ok(list));
    assert_eq!(adds(&h), before + 1);
    assert_eq!(h.state("p2"), Some(&EntityState::On { on: Some(false) }));
}

#[test]
fn commands_go_one_attribute_at_a_time_in_order() {
    let mut h = running();
    h.take();
    h.send(Event::Command {
        entity: "l1".into(),
        command: Command::TurnOn {
            brightness: Some(255),
            color_temp_kelvin: Some(3000),
            transition: None,
        },
    });
    let mut bodies = Vec::new();
    for _ in 0..3 {
        let (id, req) = last_http(&h);
        assert_eq!(
            (req.method.as_str(), req.url.as_str()),
            ("PATCH", "https://10.0.0.5:8443/v1/devices/l1")
        );
        assert!(
            req.headers
                .contains(&("authorization".into(), "Bearer tok".into()))
        );
        bodies.push(req.body.unwrap());
        let n = h
            .actions
            .iter()
            .filter(|a| matches!(a, Action::Http { .. }))
            .count();
        h.send(Event::Response {
            request: id,
            result: Ok(status(200)),
        });
        let m = h
            .actions
            .iter()
            .filter(|a| matches!(a, Action::Http { .. }))
            .count();
        assert!(m <= n + 1, "never more than one request in flight");
    }
    assert_eq!(
        bodies,
        [
            r#"[{"attributes":{"isOn":true}}]"#,
            r#"[{"attributes":{"lightLevel":100}}]"#,
            r#"[{"attributes":{"colorTemperature":3000}}]"#
        ]
    );
}

#[test]
fn disconnects_back_off_and_recover() {
    let mut h = running();
    h.send(Event::Closed {
        conn: WS,
        error: Some(NetError::new(ErrorKind::Io, "reset")),
    });
    assert_eq!(h.state("l1"), None);
    assert_eq!(h.timers.get(&T_RECONNECT), Some(&(h.now_ms + 1_000)));
    h.advance(1_000);
    h.send(Event::Closed {
        conn: WS,
        error: Some(NetError::new(ErrorKind::Io, "refused")),
    });
    assert_eq!(h.timers.get(&T_RECONNECT), Some(&(h.now_ms + 2_000)));
    h.advance(2_000);
    h.send(Event::Connected {
        conn: WS,
        certificate: Some(CERT.into()),
    });
    reply(&mut h, ok(devices()));
    assert!(h.state("l1").is_some());

    // Commands while down are dropped with a message, not queued forever.
    h.send(Event::Closed {
        conn: WS,
        error: None,
    });
    h.send(Event::Command {
        entity: "o1".into(),
        command: Command::TurnOff { transition: None },
    });
    assert!(h.messages().last().unwrap().contains("not connected"));
}

#[test]
fn a_refused_token_pairs_again_with_the_same_pin() {
    let mut h = running();
    let mut e = NetError::new(ErrorKind::Io, "HTTP 401");
    e.status = Some(401);
    h.send(Event::Closed {
        conn: WS,
        error: Some(e),
    });
    assert!(h.messages().iter().any(|m| m.contains("refused the token")));
    assert_eq!(h.stored, Some(json!({"certificate": CERT})));
    let (_, req) = last_http(&h);
    assert!(req.url.contains("/oauth/authorize"));
    assert_eq!(
        req.tls,
        Some(Tls {
            pin: Some(CERT.into())
        })
    );
}

#[test]
fn a_changed_certificate_stops_the_plugin() {
    let mut h = running();
    h.send(Event::Closed {
        conn: WS,
        error: Some(NetError::new(
            ErrorKind::CertificateMismatch,
            "certificate changed",
        )),
    });
    assert!(
        h.actions.iter().any(
            |a| matches!(a, Action::Fail { message } if message.contains("certificate changed"))
        )
    );
    assert!(
        h.send(Event::Timer { id: T_RECONNECT }).is_empty(),
        "stopped"
    );
}

#[test]
fn pkce_matches_rfc_7636() {
    assert_eq!(
        challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

/// A token taken from another tool, with no certificate saved: the first connection pins it.
#[test]
fn an_imported_token_pins_the_certificate_on_first_connect() {
    let mut h = Harness::<Dirigera>::new();
    h.stored = Some(json!({"token": "tok"}));
    h.start(json!({"host": "10.0.0.5"}));
    h.send(Event::Connected {
        conn: WS,
        certificate: Some(CERT.into()),
    });
    assert_eq!(h.stored, Some(json!({"token": "tok", "certificate": CERT})));
    let Some(Action::WebSocket { tls, .. }) = h
        .actions
        .iter()
        .find(|a| matches!(a, Action::WebSocket { .. }))
    else {
        panic!("no connection")
    };
    assert_eq!(
        tls.as_ref().and_then(|t| t.pin.clone()),
        None,
        "first connect is unpinned"
    );
}
