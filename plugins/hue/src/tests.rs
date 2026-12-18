#![allow(clippy::unwrap_used)]

use enbygg_plugin::entity::{Command, EntityState, Kind};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, Event, HttpRequest, Response};
use serde_json::{Value, json};

use crate::Hue;

type H = Harness<Hue>;

const CERT: &str = "ab12";
const BULB: &str = "a1b2c3d4-0000-4000-8000-00000000000a";
const MOTION: &str = "a1b2c3d4-0000-4000-8000-00000000001a";
const TEMP: &str = "a1b2c3d4-0000-4000-8000-00000000001b";
const LUX: &str = "a1b2c3d4-0000-4000-8000-00000000001c";
const BATTERY: &str = "a1b2c3d4-0000-4000-8000-00000000001d";
const BULB_ZB: &str = "a1b2c3d4-0000-4000-8000-0000000000zb";

/// HTTP requests since `from`: (request id, request).
fn http(h: &H, from: &mut usize) -> Vec<(u32, HttpRequest)> {
    let out = h.actions[*from..]
        .iter()
        .filter_map(|a| match a {
            Action::Http { request, http } => Some((*request, http.clone())),
            _ => None,
        })
        .collect();
    *from = h.actions.len();
    out
}

fn reply(h: &mut H, request: u32, status: u16, body: &Value) {
    h.send(Event::Response {
        request,
        result: Ok(Response {
            status,
            body: body.to_string(),
            certificate: Some(CERT.into()),
        }),
    });
}

/// Every resource on a small bridge: the bridge itself, a bulb in the living room, a motion
/// sensor with temperature, light level and battery, and a dimmer switch.
fn resources() -> Value {
    json!({"errors": [], "data": [
        {"id": "br-dev", "type": "device", "metadata": {"name": "Hue Bridge", "archetype": "bridge_v2"},
         "product_data": {"model_id": "BSB002", "manufacturer_name": "Signify Netherlands B.V."},
         "services": [{"rid": "br", "rtype": "bridge"}]},
        {"id": "br", "type": "bridge", "owner": {"rid": "br-dev", "rtype": "device"}, "bridge_id": "001788fffe41b1d4"},
        {"id": "bulb-dev", "type": "device", "metadata": {"name": "Golvlampa", "archetype": "sultan_bulb"},
         "product_data": {"model_id": "LCA001", "manufacturer_name": "Signify Netherlands B.V.",
                          "product_name": "Hue color lamp", "software_version": "1.122.2"},
         "services": [{"rid": BULB, "rtype": "light"}, {"rid": BULB_ZB, "rtype": "zigbee_connectivity"}]},
        {"id": BULB, "type": "light", "owner": {"rid": "bulb-dev", "rtype": "device"},
         "metadata": {"name": "Golvlampa", "archetype": "sultan_bulb"},
         "on": {"on": true}, "dimming": {"brightness": 50.0, "min_dim_level": 0.2},
         "color_temperature": {"mirek": 366, "mirek_valid": true,
                               "mirek_schema": {"mirek_minimum": 153, "mirek_maximum": 500}},
         "color": {"xy": {"x": 0.45, "y": 0.41}}, "mode": "normal"},
        {"id": BULB_ZB, "type": "zigbee_connectivity", "owner": {"rid": "bulb-dev", "rtype": "device"},
         "status": "connected"},
        {"id": "room-1", "type": "room", "metadata": {"name": "Vardagsrum", "archetype": "living_room"},
         "children": [{"rid": "bulb-dev", "rtype": "device"}]},
        {"id": "ms-dev", "type": "device", "metadata": {"name": "Hall sensor", "archetype": "unknown_archetype"},
         "product_data": {"model_id": "SML001", "manufacturer_name": "Signify Netherlands B.V.",
                          "product_name": "Hue motion sensor"},
         "services": [{"rid": MOTION, "rtype": "motion"}]},
        {"id": MOTION, "type": "motion", "owner": {"rid": "ms-dev", "rtype": "device"}, "enabled": true,
         "motion": {"motion": false, "motion_valid": true,
                    "motion_report": {"changed": "2026-12-18T20:00:00.000Z", "motion": false}}},
        {"id": TEMP, "type": "temperature", "owner": {"rid": "ms-dev", "rtype": "device"}, "enabled": true,
         "temperature": {"temperature": 21.37, "temperature_valid": true,
                         "temperature_report": {"changed": "2026-12-18T20:00:00.000Z", "temperature": 21.37}}},
        {"id": LUX, "type": "light_level", "owner": {"rid": "ms-dev", "rtype": "device"}, "enabled": true,
         "light": {"light_level": 20001, "light_level_valid": true,
                   "light_level_report": {"changed": "2026-12-18T20:00:00.000Z", "light_level": 20001}}},
        {"id": BATTERY, "type": "device_power", "owner": {"rid": "ms-dev", "rtype": "device"},
         "power_state": {"battery_state": "normal", "battery_level": 74}},
        {"id": "bulb-power", "type": "device_power", "owner": {"rid": "bulb-dev", "rtype": "device"},
         "power_state": {}},
        {"id": "dim-dev", "type": "device", "metadata": {"name": "Dimmer", "archetype": "unknown_archetype"},
         "product_data": {"model_id": "RWL022", "manufacturer_name": "Signify Netherlands B.V.",
                          "product_name": "Hue dimmer switch"}},
        {"id": "btn-1", "type": "button", "owner": {"rid": "dim-dev", "rtype": "device"},
         "metadata": {"control_id": 1}, "button": {"last_event": "short_release"}},
        {"id": "ent-1", "type": "entertainment", "owner": {"rid": "bulb-dev", "rtype": "device"}}
    ]})
}

/// A plugin that is paired and connected, with the event stream open.
fn connected() -> (H, usize) {
    let mut h = H::new();
    h.stored = Some(json!({"key": "app-key", "client_key": "ck", "certificate": CERT}));
    h.start(json!({"host": "192.168.1.30"}));
    let Some(Action::Connect {
        conn,
        host,
        port,
        tls,
    }) = h
        .actions
        .iter()
        .find(|a| matches!(a, Action::Connect { .. }))
        .cloned()
    else {
        panic!("no connect")
    };
    assert_eq!((host.as_str(), port), ("192.168.1.30", 443));
    assert_eq!(
        tls.unwrap().pin.as_deref(),
        Some(CERT),
        "the pinned certificate"
    );
    h.send(Event::Connected {
        conn,
        certificate: Some(CERT.into()),
    });
    let Some(Action::Send { data, .. }) = h.actions.last().cloned() else {
        panic!("no stream request")
    };
    let req = String::from_utf8(data).unwrap();
    assert!(
        req.starts_with("GET /eventstream/clip/v2 HTTP/1.1\r\n"),
        "{req}"
    );
    assert!(req.contains("hue-application-key: app-key\r\n"), "{req}");
    let mut seen = 0;
    h.send(Event::Received {
        conn,
        data: b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n: hi\n\n".to_vec(),
    });
    let reqs = http(&h, &mut seen);
    assert_eq!(reqs.len(), 1);
    let (id, r) = &reqs[0];
    assert_eq!(
        (r.method.as_str(), r.url.as_str()),
        ("GET", "https://192.168.1.30/clip/v2/resource")
    );
    assert!(
        r.headers
            .contains(&("hue-application-key".into(), "app-key".into()))
    );
    reply(&mut h, *id, 200, &resources());
    (h, seen)
}

fn event(h: &mut H, events: &Value) {
    let conn = h.plugin.conn;
    h.send(Event::Received {
        conn,
        data: format!("id: 1:0\ndata: {events}\n\n").into_bytes(),
    });
}

#[test]
fn pairs_with_the_link_button_and_pins_the_certificate() {
    let mut h = H::new();
    h.start(json!({"host": "192.168.1.30"}));
    let mut seen = 0;
    let (id, r) = http(&h, &mut seen).remove(0);
    assert_eq!(
        (r.method.as_str(), r.url.as_str()),
        ("POST", "https://192.168.1.30/api")
    );
    assert_eq!(r.tls.as_ref().unwrap().pin, None, "trust on first use");
    let body: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["generateclientkey"], json!(true));
    // Not pressed yet: ask once, then keep trying.
    let not_yet =
        json!([{"error": {"type": 101, "address": "", "description": "link button not pressed"}}]);
    reply(&mut h, id, 200, &not_yet);
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("press the round link button"))
    );
    h.advance(2_000);
    let (id, r) = http(&h, &mut seen).remove(0);
    assert_eq!(
        r.tls.as_ref().unwrap().pin.as_deref(),
        Some(CERT),
        "pinned from the first reply"
    );
    reply(&mut h, id, 200, &not_yet);
    let asks = h
        .messages()
        .iter()
        .filter(|m| m.contains("press the round"))
        .count();
    assert_eq!(asks, 1, "asked once");
    h.advance(2_000);
    let (id, _) = http(&h, &mut seen).remove(0);
    reply(
        &mut h,
        id,
        200,
        &json!([{"success": {"username": "new-key", "clientkey": "CK"}}]),
    );
    assert_eq!(
        h.stored,
        Some(json!({"key": "new-key", "client_key": "CK", "certificate": CERT}))
    );
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Connect { .. }))
    );
}

#[test]
fn resources_become_entities() {
    let (h, _) = connected();
    let keys: Vec<&str> = h.entities.keys().map(String::as_str).collect();
    let mut want = vec![BULB, MOTION, TEMP, LUX, BATTERY, "btn-1"];
    want.sort_unstable();
    assert_eq!(keys, want, "no bridge, entertainment or mains device_power");

    let bulb = &h.entities[BULB];
    assert_eq!(bulb.name, "Golvlampa");
    assert_eq!(
        bulb.kind,
        Kind::Light {
            brightness: true,
            color_temp_kelvin: Some((2000, 6536))
        }
    );
    let dev = bulb.device.as_ref().unwrap();
    assert_eq!(dev.room.as_deref(), Some("Vardagsrum"));
    assert_eq!(dev.model.as_deref(), Some("Hue color lamp (LCA001)"));
    assert_eq!(dev.sw_version.as_deref(), Some("1.122.2"));
    assert_eq!(
        h.state(BULB),
        Some(&EntityState::Light {
            on: Some(true),
            brightness: Some(128),
            color_temp_kelvin: Some(2732)
        })
    );
    assert_eq!(h.entities[MOTION].name, "Hall sensor Motion");
    assert_eq!(h.state(MOTION), Some(&EntityState::On { on: Some(false) }));
    assert_eq!(h.number(TEMP), Some(21.37));
    assert_eq!(h.number(LUX), Some(100.0), "10000 × log10(lux) + 1");
    assert_eq!(h.number(BATTERY), Some(74.0));
    assert!(h.entities[BATTERY].diagnostic);
    assert_eq!(
        h.state("btn-1"),
        Some(&EntityState::Text {
            value: Some("short_release".into())
        })
    );
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("connected, 6 entities"))
    );
}

#[test]
fn live_events_update_and_reachability_follows() {
    let (mut h, _) = connected();
    event(
        &mut h,
        &json!([{"type": "update", "data": [
            {"id": MOTION, "type": "motion", "motion": {"motion": true, "motion_report": {"motion": true}}},
            {"id": BULB, "type": "light", "on": {"on": false}}]}]),
    );
    assert_eq!(h.state(MOTION), Some(&EntityState::On { on: Some(true) }));
    assert!(matches!(
        h.state(BULB),
        Some(EntityState::Light {
            on: Some(false),
            brightness: Some(128),
            ..
        })
    ));
    // The bulb loses power: the bridge can't reach it.
    event(
        &mut h,
        &json!([{"type": "update", "data": [
            {"id": BULB_ZB, "type": "zigbee_connectivity", "status": "connectivity_issue"}]}]),
    );
    assert_eq!(h.state(BULB), None);
    assert!(h.state(MOTION).is_some());
    event(
        &mut h,
        &json!([{"type": "update", "data": [
            {"id": BULB_ZB, "type": "zigbee_connectivity", "status": "connected"}]}]),
    );
    assert!(h.state(BULB).is_some());
}

#[test]
fn commands_and_a_new_device() {
    let (mut h, mut seen) = connected();
    h.send(Event::Command {
        entity: BULB.into(),
        command: Command::TurnOn {
            brightness: Some(255),
            color_temp_kelvin: Some(2700),
            transition: Some(0.5),
        },
    });
    let (id, r) = http(&h, &mut seen).remove(0);
    assert_eq!(
        (r.method.as_str(), r.url.as_str()),
        (
            "PUT",
            format!("https://192.168.1.30/clip/v2/resource/light/{BULB}").as_str()
        )
    );
    let body: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"on": {"on": true}, "dimming": {"brightness": 100.0},
               "color_temperature": {"mirek": 370}, "dynamics": {"duration": 500}})
    );
    reply(
        &mut h,
        id,
        207,
        &json!({"errors": [{"description": "device unreachable"}]}),
    );
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("Golvlampa: the bridge did not take"))
    );

    // A device paired in the Hue app: the list is read again.
    event(
        &mut h,
        &json!([{"type": "add", "data": [{"id": "x", "type": "device"}]}]),
    );
    let reqs = http(&h, &mut seen);
    assert_eq!(reqs[0].1.url, "https://192.168.1.30/clip/v2/resource");
}

#[test]
fn a_refused_key_pairs_again_and_a_lost_stream_reconnects() {
    let (mut h, mut seen) = connected();
    let conn = h.plugin.conn;
    h.send(Event::Closed { conn, error: None });
    assert!(h.states.values().all(Option::is_none));
    h.advance(1_000);
    let new_conn = h.plugin.conn;
    assert_ne!(new_conn, conn);
    h.send(Event::Connected {
        conn: new_conn,
        certificate: Some(CERT.into()),
    });
    h.send(Event::Received {
        conn: new_conn,
        data: b"HTTP/1.1 403 Forbidden\r\n\r\n".to_vec(),
    });
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("refused enbygg's key; pairing again"))
    );
    let reqs = http(&h, &mut seen);
    assert_eq!(reqs.last().unwrap().1.url, "https://192.168.1.30/api");
    assert_eq!(h.stored.as_ref().unwrap()["key"], Value::Null);
    assert_eq!(h.stored.as_ref().unwrap()["certificate"], json!(CERT));
}
