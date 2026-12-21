#![allow(clippy::unwrap_used)]

use enbygg_plugin::entity::{Command, EntityState, Kind};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, Event, HttpRequest, NetError, Response};
use serde_json::{Value, json};

use crate::{Shelly, base64, model};

type H = Harness<Shelly>;

/// The newest HTTP request: its id and URL.
fn last_request(h: &H) -> (u32, String) {
    h.actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::Http { request, http } => Some((*request, http.url.clone())),
            _ => None,
        })
        .unwrap()
}

fn requests(h: &H) -> Vec<HttpRequest> {
    h.actions
        .iter()
        .filter_map(|a| match a {
            Action::Http { http, .. } => Some(http.clone()),
            _ => None,
        })
        .collect()
}

/// Answer the newest request, checking it went where expected.
fn answer(h: &mut H, path: &str, body: Value) {
    let (id, url) = last_request(h);
    assert!(url.ends_with(path), "asked for {url}, expected {path}");
    h.send(Event::Response {
        request: id,
        result: Ok(Response {
            status: 200,
            body: body.to_string(),
            certificate: None,
        }),
    });
}

fn fail(h: &mut H) {
    let (id, _) = last_request(h);
    h.send(Event::Response {
        request: id,
        result: Err(NetError {
            kind: enbygg_plugin::ErrorKind::Io,
            message: "no route to host".into(),
            status: None,
        }),
    });
}

fn on(h: &H, key: &str) -> Option<bool> {
    match h.state(key) {
        Some(EntityState::On { on }) => *on,
        _ => None,
    }
}

// What a real first-generation Plug S answers (firmware 1.11.2).
fn plug_s_info() -> Value {
    json!({"type":"SHPLG-S","mac":"B4E62D7AEED2","auth":false,"fw":"20210727-201754/v1.11.2-g25b6953","num_outputs":1,"num_meters":1})
}

fn plug_s_status(ison: bool, power: f64, total: f64) -> Value {
    json!({
        "wifi_sta": {"connected": true, "ssid": "home", "ip": "192.168.101.195", "rssi": -61},
        "relays": [{"ison": ison, "has_timer": false, "overpower": false, "source": "http"}],
        "meters": [{"power": power, "overpower": 0.0, "is_valid": true, "counters": [0.0, 0.0, 0.0], "total": total}],
        "temperature": 33.19, "overtemperature": false,
        "update": {"status": "pending", "has_update": true},
        "has_update": true
    })
}

fn gen1_plug(h: &mut H) {
    h.start(json!({"host": "192.168.101.195"}));
    answer(h, "/shelly", plug_s_info());
    answer(
        h,
        "/settings",
        json!({"name": null, "relays": [{"name": null}]}),
    );
    answer(h, "/status", plug_s_status(true, 0.0, 9_579_483.0));
}

#[test]
fn gen1_plug_s_becomes_a_switch_with_power_and_energy() {
    let mut h = H::new();
    gen1_plug(&mut h);
    let sw = &h.entities["switch:0"];
    assert_eq!(sw.kind.domain(), "switch");
    assert_eq!(sw.name, "Shelly Plug S");
    let d = sw.device.as_ref().unwrap();
    assert_eq!(d.key, "shelly-b4e62d7aeed2");
    assert_eq!(d.model.as_deref(), Some("Shelly Plug S"));
    assert_eq!(
        d.sw_version.as_deref(),
        Some("20210727-201754/v1.11.2-g25b6953")
    );
    assert_eq!(on(&h, "switch:0"), Some(true));
    assert_eq!(h.entities["switch:0:power"].name, "Shelly Plug S power");
    assert_eq!(h.number("switch:0:power"), Some(0.0));
    // 9 579 483 watt-minutes.
    let kwh = h.number("switch:0:energy").unwrap();
    assert!((kwh - 159.658).abs() < 0.001, "{kwh}");
    match &h.entities["switch:0:energy"].kind {
        Kind::Sensor {
            unit, device_class, ..
        } => {
            assert_eq!(unit.as_deref(), Some("kWh"));
            assert_eq!(device_class.as_deref(), Some("energy"));
        }
        k => panic!("{k:?}"),
    }
    assert!(h.entities["temperature"].diagnostic);
    assert_eq!(h.number("temperature"), Some(33.19));
    assert_eq!(on(&h, "update"), Some(true));
    assert_eq!(h.number("signal"), Some(-61.0));
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("found a Shelly Plug S (Gen 1)"))
    );

    // Read again after the poll interval; a change shows.
    h.take();
    h.advance(5_000);
    answer(&mut h, "/status", plug_s_status(true, 1234.5, 9_600_000.0));
    assert_eq!(h.number("switch:0:power"), Some(1234.5));
}

#[test]
fn gen1_switching() {
    let mut h = H::new();
    gen1_plug(&mut h);
    h.send(Event::Command {
        entity: "switch:0".into(),
        command: Command::TurnOff { transition: None },
    });
    answer(
        &mut h,
        "/relay/0?turn=off",
        json!({"ison": false, "has_timer": false}),
    );
    assert_eq!(on(&h, "switch:0"), Some(false));
    h.send(Event::Command {
        entity: "switch:0".into(),
        command: Command::TurnOn {
            brightness: None,
            color_temp_kelvin: None,
            transition: None,
        },
    });
    answer(&mut h, "/relay/0?turn=on", json!({"ison": true}));
    assert_eq!(on(&h, "switch:0"), Some(true));
}

#[test]
fn losing_contact_marks_unavailable_and_recovers() {
    let mut h = H::new();
    gen1_plug(&mut h);
    h.take();
    h.advance(5_000);
    fail(&mut h);
    assert_eq!(h.state("switch:0"), None);
    assert!(h.messages().iter().any(|m| m.contains("lost contact")));
    // A second failure doesn't log again, and waits longer.
    h.take();
    h.advance(5_000);
    fail(&mut h);
    assert!(h.messages().iter().all(|m| !m.contains("lost contact")));
    h.take();
    h.advance(15_000);
    answer(&mut h, "/status", plug_s_status(false, 0.0, 9_579_483.0));
    assert_eq!(on(&h, "switch:0"), Some(false));
    assert!(h.messages().iter().any(|m| m.contains("in contact again")));
}

#[test]
fn gen1_login() {
    let mut h = H::new();
    h.start(json!({"host": "10.0.0.5"}));
    let mut info = plug_s_info();
    info["auth"] = json!(true);
    answer(&mut h, "/shelly", info.clone());
    assert!(h.messages().iter().any(|m| m.contains("set `password`")));

    let mut h = H::new();
    h.start(json!({"host": "10.0.0.5", "password": "secret"}));
    answer(&mut h, "/shelly", info);
    let r = requests(&h).pop().unwrap();
    assert!(r.url.ends_with("/settings"));
    assert!(r.headers.contains(&(
        "Authorization".into(),
        format!("Basic {}", base64(b"admin:secret"))
    )));
}

#[test]
fn gen2_names_live_updates_and_switching() {
    let mut h = H::new();
    h.start(json!({"host": "10.0.0.7"}));
    answer(
        &mut h,
        "/shelly",
        json!({"name": null, "id": "shellyplusplugs-abc123", "mac": "ABC123", "model": "SNPL-00112EU", "gen": 2, "ver": "1.4.4", "app": "PlusPlugS", "auth_en": false}),
    );
    answer(
        &mut h,
        "/rpc/Shelly.GetConfig",
        json!({"sys": {"device": {"name": "Kitchen plug"}}, "switch:0": {"id": 0, "name": "Dishwasher"}}),
    );
    answer(
        &mut h,
        "/rpc/Shelly.GetStatus",
        json!({
            "switch:0": {"id": 0, "output": true, "apower": 1820.4, "voltage": 231.2, "current": 7.9,
                          "aenergy": {"total": 45678.9}, "temperature": {"tC": 41.0}},
            "sys": {"available_updates": {}},
            "wifi": {"rssi": -55}
        }),
    );
    assert_eq!(h.entities["switch:0"].name, "Dishwasher");
    assert_eq!(h.entities["switch:0:power"].name, "Dishwasher power");
    assert_eq!(
        h.entities["switch:0"].device.as_ref().unwrap().name,
        "Kitchen plug"
    );
    assert_eq!(
        h.entities["switch:0"]
            .device
            .as_ref()
            .unwrap()
            .model
            .as_deref(),
        Some("Shelly Plus Plug S")
    );
    assert_eq!(h.number("switch:0:voltage"), Some(231.2));
    assert!((h.number("switch:0:energy").unwrap() - 45.6789).abs() < 1e-9);
    assert_eq!(on(&h, "update"), Some(false));

    // The live connection: open, subscribe with our own src, then changes arrive at once.
    let ws = h.actions.iter().find_map(|a| match a {
        Action::WebSocket { url, .. } => Some(url.clone()),
        _ => None,
    });
    assert_eq!(ws.as_deref(), Some("ws://10.0.0.7/rpc"));
    h.take();
    h.send(Event::Connected {
        conn: 1,
        certificate: None,
    });
    let sent = h.actions.iter().find_map(|a| match a {
        Action::WsSend { text, .. } => Some(text.clone()),
        _ => None,
    });
    assert!(sent.unwrap().contains("Shelly.GetStatus"));
    h.send(Event::Message {
        conn: 1,
        text: json!({"src": "shellyplusplugs-abc123", "dst": "enbygg-x", "method": "NotifyStatus",
                     "params": {"ts": 1.0, "switch:0": {"id": 0, "output": false, "apower": 0.0}}})
        .to_string(),
    });
    assert_eq!(on(&h, "switch:0"), Some(false));
    assert_eq!(h.number("switch:0:power"), Some(0.0));
    // Fields not in the notification keep their values.
    assert_eq!(h.number("switch:0:voltage"), Some(231.2));

    h.send(Event::Command {
        entity: "switch:0".into(),
        command: Command::TurnOn {
            brightness: None,
            color_temp_kelvin: None,
            transition: None,
        },
    });
    answer(
        &mut h,
        "/rpc/Switch.Set?id=0&on=true",
        json!({"was_on": false}),
    );
    assert_eq!(on(&h, "switch:0"), Some(true));
}

#[test]
fn gen2_with_login_is_refused_clearly() {
    let mut h = H::new();
    h.start(json!({"host": "10.0.0.7"}));
    answer(
        &mut h,
        "/shelly",
        json!({"id": "shellypro4pm-1", "gen": 2, "app": "Pro4PM", "ver": "1.4.4", "auth_en": true}),
    );
    assert!(h.messages().iter().any(|m| m.contains("login password")));
}

#[test]
fn several_relays_get_numbers() {
    let mut h = H::new();
    h.start(json!({"host": "10.0.0.8"}));
    answer(
        &mut h,
        "/shelly",
        json!({"type": "SHSW-25", "mac": "AA", "auth": false, "fw": "x"}),
    );
    answer(
        &mut h,
        "/settings",
        json!({"name": "Hall", "relays": [{"name": null}, {"name": "Fan"}]}),
    );
    answer(
        &mut h,
        "/status",
        json!({"relays": [{"ison": false}, {"ison": true}],
               "meters": [{"power": 0, "total": 60000, "is_valid": true}, {"power": 12, "total": 120000, "is_valid": true}],
               "tmp": {"tC": 50.2}}),
    );
    assert_eq!(h.entities["switch:0"].name, "Hall 1");
    assert_eq!(h.entities["switch:1"].name, "Fan");
    assert_eq!(h.entities["switch:1:energy"].name, "Fan energy");
    assert_eq!(h.number("switch:1:energy"), Some(2.0));
    assert_eq!(h.number("temperature"), Some(50.2));
}

#[test]
fn model_names() {
    assert_eq!(model::model_name(Some("SHPLG-S"), None), "Shelly Plug S");
    assert_eq!(
        model::model_name(None, Some("PlusPlugS")),
        "Shelly Plus Plug S"
    );
    assert_eq!(model::model_name(None, Some("Pro4PM")), "Shelly Pro 4PM");
    assert_eq!(model::model_name(None, Some("Plus1PM")), "Shelly Plus 1PM");
    assert_eq!(base64(b"admin:secret"), "YWRtaW46c2VjcmV0");
    assert_eq!(base64(b"ab"), "YWI=");
}
