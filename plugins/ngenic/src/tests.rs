#![allow(clippy::unwrap_used)]

use enbygg_plugin::entity::{EntityState, Kind, StateClass};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, ErrorKind, Event, HttpRequest, NetError, Response, Tls};
use serde_json::{Value, json};

use crate::{API, Ngenic};

type H = Harness<Ngenic>;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const TUNE: &str = "f453152b-98d9-e611-80c3-0123456789ab";
const ROOM: &str = "f8600246-1fdf-e611-80c3-123456789abc";
const GATEWAY: &str = "f253152b-98d9-e611-80c3-456789abcdef";
const CONTROLLER: &str = "c253152b-98d9-e611-80c3-456789abcdef";
const SENSOR: &str = "78668e1c-1fdf-e611-80c3-23456789abcd";
const INTERNAL: &str = "e253152b-98d9-e611-80c3-456789abcdef";
// Tracks as on a real account: optical on a district heating meter, two on HAN ports, and a
// device type the API description does not list.
const TRACK_HEAT: &str = "7a3e0c11-5b2d-4e8f-9a61-0c4d2e8f1a09";
const TRACK_EL: &str = "3c9d5e72-81a4-4b06-bf3e-6a2d9c0e4b11";
const TRACK_EL2: &str = "9e1f7a40-2c65-4d3b-8e90-b47c15d2a611";
const ODD: &str = "5d27c8e9-46b0-4f1a-a3c8-e0b96f2d7123";
/// What every Track lists, whatever it is connected to.
const TRACK_TYPES: &[&str] = &[
    "power_kW",
    "produced_power_kW",
    "energy_kWH",
    "produced_energy_kWH",
    "L1_current_A",
    "L2_current_A",
    "L3_current_A",
    "L1_voltage_V",
    "L2_voltage_V",
    "L3_voltage_V",
    "flow_litre_per_hour",
    "inlet_flow_temperature_C",
    "return_temperature_C",
];
// A second Tune on the same account.
const CABIN: &str = "a453152b-98d9-e611-80c3-0123456789ab";
const CABIN_GATEWAY: &str = "a253152b-98d9-e611-80c3-456789abcdef";
const CABIN_SENSOR: &str = "a8668e1c-1fdf-e611-80c3-23456789abcd";

fn node(uuid: &str, node_type: i64, device_type: i64, children: Value) -> Value {
    track(uuid, node_type, device_type, 0, children)
}

fn track(uuid: &str, node_type: i64, device_type: i64, mode: i64, children: Value) -> Value {
    json!({"uuid": uuid, "active": true, "parentUuid": null, "type": node_type,
           "device": {"uuid": "d0000000-0000-0000-0000-000000000000", "isConnected": true,
                      "type": device_type, "typeSpecificMode": mode},
           "children": children})
}

fn value(v: f64) -> (u16, Value) {
    (
        200,
        json!({"hasValue": true, "time": "2026-12-19T10:00:00 Europe/Stockholm", "value": v}),
    )
}

/// A fake Ngenic API (v3.0.0). Villa Rosebud has a gateway, a controller, a room sensor and an
/// internal node, nested as the API returns them; the cabin has a gateway and one sensor.
/// `GET /tunes` lists only UUIDs, as the v3 description documents: names come from
/// `GET /tunes/{tune}`.
fn account(path: &str, tunes: &[&str]) -> (u16, Value) {
    let p = path.strip_prefix(API).unwrap_or(path);
    let t = format!("/tunes/{TUNE}");
    let c = format!("/tunes/{CABIN}");
    let latest = |tune: &str, node: &str, kind: &str| {
        format!("{tune}/measurements/{node}/latest?type={kind}")
    };
    match p {
        "/tunes?page=0&pageSize=100" => (
            200,
            Value::Array(tunes.iter().map(|id| json!({"tuneUuid": id})).collect()),
        ),
        _ if p == t => (
            200,
            json!({"uuid": TUNE, "name": "Villa Rosebud", "isNetworkConnected": true,
                   "roomToControlUuid": ROOM}),
        ),
        _ if p == format!("{t}/rooms") => (
            200,
            json!([{"uuid": ROOM, "name": "Vardagsrum", "nodeUuid": SENSOR,
                    "targetTemperature": 21.5, "activeControl": true}]),
        ),
        _ if p == format!("{t}/gateway/nodes") => (
            200,
            json!([node(
                GATEWAY,
                2,
                2,
                json!([
                    node(CONTROLLER, 1, 1, json!([])),
                    node(SENSOR, 0, 0, json!([])),
                    node(INTERNAL, 3, 3, json!([])),
                    track(TRACK_HEAT, 0, 9, 2, json!([])),
                    node(TRACK_EL, 0, 11, json!([])),
                    node(TRACK_EL2, 0, 11, json!([])),
                    node(ODD, 0, 23, json!([])),
                ])
            )]),
        ),
        _ if p == format!("{t}/measurements/{SENSOR}/types") => (
            200,
            json!([
                "temperature_C",
                "humidity_relative_percent",
                "target_temperature_C",
                "bad&type"
            ]),
        ),
        _ if p == format!("{t}/measurements/{CONTROLLER}/types") => {
            (200, json!(["temperature_C", "control_value_C"]))
        }
        _ if p == format!("{t}/measurements/{GATEWAY}/types") => (200, json!([])),
        _ if [TRACK_HEAT, TRACK_EL, TRACK_EL2, ODD]
            .iter()
            .any(|n| p == format!("{t}/measurements/{n}/types")) =>
        {
            (200, json!(TRACK_TYPES))
        }
        _ if p.contains("&period=PT1H") => history(p),
        // `latest` does not serve energy.
        _ if p.contains("/latest?type=energy_kWH")
            || p.contains("/latest?type=produced_energy_kWH") =>
        {
            (400, json!("Type energy_kWH is not supported for latest"))
        }
        _ if p == latest(&t, TRACK_HEAT, "power_kW") => value(1.2),
        _ if p == latest(&t, TRACK_EL, "power_kW") => value(10.9),
        _ if p == latest(&t, TRACK_EL, "produced_power_kW") => value(0.0),
        _ if p == latest(&t, TRACK_EL, "L1_current_A") => value(4.2),
        _ if p == latest(&t, TRACK_EL2, "power_kW") => value(0.5),
        // Every other Track type: nothing.
        _ if [TRACK_HEAT, TRACK_EL, TRACK_EL2, ODD]
            .iter()
            .any(|n| p.starts_with(&format!("{t}/measurements/{n}/latest"))) =>
        {
            (204, Value::Null)
        }
        _ if p == format!("{t}/measurements/{INTERNAL}/types") => {
            (403, json!({"title": "Forbidden"}))
        }
        _ if p == latest(&t, SENSOR, "temperature_C") => value(21.875),
        _ if p == latest(&t, SENSOR, "humidity_relative_percent") => value(41.0),
        _ if p == latest(&t, SENSOR, "target_temperature_C") => value(21.5),
        _ if p == latest(&t, CONTROLLER, "temperature_C") => value(-3.25),
        _ if p == latest(&t, CONTROLLER, "control_value_C") => {
            (200, json!({"hasValue": false, "time": null, "value": null}))
        }
        _ if p == format!("{t}/nodestatus") => (
            200,
            json!([
                {"nodeUuid": SENSOR, "battery": 6, "maxBattery": 7, "radioStatus": 3, "maxRadioStatus": 4, "isConnected": true},
                {"nodeUuid": CONTROLLER, "battery": 0, "maxBattery": 0, "radioStatus": 4, "maxRadioStatus": 4, "isConnected": true},
                {"nodeUuid": GATEWAY, "battery": 0, "maxBattery": 0, "radioStatus": 0, "maxRadioStatus": 0, "isConnected": true},
            ]),
        ),
        // The cabin.
        _ if p == c => (
            200,
            json!({"uuid": CABIN, "name": "Sommarstuga", "isNetworkConnected": false}),
        ),
        _ if p == format!("{c}/rooms") => (
            200,
            json!([{"uuid": "a8600246-1fdf-e611-80c3-123456789abc", "name": "Stuga",
                    "nodeUuid": CABIN_SENSOR, "targetTemperature": 8.0}]),
        ),
        _ if p == format!("{c}/gateway/nodes") => (
            200,
            json!([node(
                CABIN_GATEWAY,
                2,
                2,
                json!([node(CABIN_SENSOR, 0, 4, json!([]))])
            )]),
        ),
        _ if p == format!("{c}/measurements/{CABIN_SENSOR}/types") => {
            (200, json!(["temperature_C"]))
        }
        _ if p == format!("{c}/measurements/{CABIN_GATEWAY}/types") => (200, json!([])),
        _ if p == latest(&c, CABIN_SENSOR, "temperature_C") => value(7.5),
        _ if p == format!("{c}/nodestatus") => (200, json!([])),
        _ => (404, json!({"title": "Not Found"})),
    }
}

/// kWh per hour each Track has, as hourly history (`latest` does not serve energy); the heat
/// Track and the second HAN Track produce nothing, and the odd device has no data at all.
fn per_hour(node: &str, kind: &str) -> Option<f64> {
    match (node, kind) {
        (TRACK_HEAT, "energy_kWH") => Some(3.0),
        (TRACK_EL, "energy_kWH") => Some(1.5),
        (TRACK_EL, "produced_energy_kWH") => Some(0.0),
        (TRACK_EL2, "energy_kWH") => Some(0.5),
        _ => None,
    }
}

/// `GET /tunes/{t}/measurements/{node}?type=…&from=…&to=…&period=PT1H`.
fn history(p: &str) -> (u16, Value) {
    let q = |k: &str| {
        p.split(['?', '&'])
            .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
            .unwrap()
    };
    let node = p.split('/').nth(4).unwrap().split('?').next().unwrap();
    let Some(v) = per_hour(node, q("type")) else {
        return (204, Value::Null);
    };
    let (from, to) = (
        crate::parse_utc(q("from")).unwrap(),
        crate::parse_utc(q("to")).unwrap(),
    );
    let hours: Vec<Value> = (0..)
        .map(|i| from + i * crate::HOUR_MS)
        .take_while(|t| *t < to)
        .map(|t| json!({"hasValue": true, "max": null, "min": null, "time": crate::iso(t), "value": v}))
        .collect();
    (200, json!(hours))
}

fn api(path: &str) -> (u16, Value) {
    account(path, &[TUNE])
}

fn both(path: &str) -> (u16, Value) {
    account(path, &[TUNE, CABIN])
}

/// The request the plugin is waiting on, if any (it sends one at a time).
fn waiting(h: &H) -> Option<(u32, HttpRequest)> {
    let (id, _, _) = h.plugin.in_flight.clone()?;
    h.actions.iter().rev().find_map(|a| match a {
        Action::Http { request, http } if *request == id => Some((id, http.clone())),
        _ => None,
    })
}

/// Answer every request with `f` until the plugin goes quiet, letting the clock run for its
/// spacing between requests; returns the requests seen.
fn serve_with(h: &mut H, f: impl Fn(&str) -> (u16, Value)) -> Vec<HttpRequest> {
    serve_timed(h, f).into_iter().map(|(_, r)| r).collect()
}

/// Like `serve_with`, with the time each request went out.
fn serve_timed(h: &mut H, f: impl Fn(&str) -> (u16, Value)) -> Vec<(i64, HttpRequest)> {
    let mut seen = Vec::new();
    loop {
        let Some((id, req)) = waiting(h) else {
            // Waiting for the spacing (or a rate-limit pause) before the next request?
            match h.timers.get(&2).copied() {
                Some(due) => {
                    h.advance(due - h.now_ms);
                    continue;
                }
                None => break,
            }
        };
        let (status, body) = f(&req.url);
        seen.push((h.now_ms, req));
        h.send(Event::Response {
            request: id,
            result: Ok(Response {
                status,
                body: if status == 204 {
                    String::new()
                } else {
                    body.to_string()
                },
                certificate: None,
            }),
        });
    }
    seen
}

fn serve(h: &mut H) -> Vec<HttpRequest> {
    serve_with(h, api)
}

fn run(config: Value, f: impl Fn(&str) -> (u16, Value)) -> (H, Vec<HttpRequest>) {
    let mut h = H::new();
    h.start(config);
    let reqs = serve_with(&mut h, f);
    (h, reqs)
}

fn started() -> (H, Vec<HttpRequest>) {
    run(json!({"use": "ngenic", "token": TOKEN}), api)
}

fn name(h: &H, key: &str) -> String {
    h.entities
        .get(key)
        .map(|e| e.name.clone())
        .unwrap_or_default()
}

fn on(h: &H, key: &str) -> Option<bool> {
    match h.state(key) {
        Some(EntityState::On { on }) => *on,
        _ => None,
    }
}

fn adds(h: &H) -> usize {
    h.actions
        .iter()
        .filter(|a| matches!(a, Action::AddEntity { .. }))
        .count()
}

fn log(h: &H) -> String {
    h.messages().join("\n")
}

fn log_has(h: &H, text: &str) -> bool {
    h.messages().iter().any(|m| m.contains(text))
}

#[test]
fn requests_use_the_token_and_public_tls() {
    let (_, reqs) = started();
    assert!(!reqs.is_empty());
    assert!(reqs[0].url.ends_with("/tunes?page=0&pageSize=100"));
    for r in &reqs {
        assert_eq!(r.method, "GET");
        assert!(
            r.url.starts_with("https://app.ngenic.se/api/v3/"),
            "{}",
            r.url
        );
        assert!(
            r.headers
                .contains(&("authorization".into(), format!("Bearer {TOKEN}")))
        );
        assert_eq!(r.tls, Some(Tls::public()));
    }
}

#[test]
fn discovers_rooms_nodes_and_measurements() {
    let (h, _) = started();

    // The room sensor, named after its room, in that room.
    let temp = format!("{SENSOR}:temperature_C");
    assert_eq!(name(&h, &temp), "Vardagsrum sensor temperature");
    let e = &h.entities[&temp];
    assert_eq!(
        e.kind,
        Kind::Sensor {
            device_class: Some("temperature".into()),
            unit: Some("°C".into()),
            state_class: Some(StateClass::Measurement),
            precision: Some(1)
        }
    );
    let device = e.device.clone().unwrap();
    assert_eq!(device.room.as_deref(), Some("Vardagsrum"));
    assert_eq!(device.manufacturer.as_deref(), Some("Ngenic"));
    assert_eq!(device.model.as_deref(), Some("Tune sensor"));
    assert_eq!(h.number(&temp), Some(21.875));
    assert_eq!(
        h.number(&format!("{SENSOR}:humidity_relative_percent")),
        Some(41.0)
    );
    assert_eq!(
        h.number(&format!("{SENSOR}:target_temperature_C")),
        Some(21.5)
    );

    // The controller measures the outdoor temperature.
    let outdoor = format!("{CONTROLLER}:temperature_C");
    assert_eq!(name(&h, &outdoor), "Outdoor temperature");
    assert_eq!(h.number(&outdoor), Some(-3.25));
    // A type without a value yet is no sensor (yet).
    assert!(
        !h.entities
            .contains_key(&format!("{CONTROLLER}:control_value_C"))
    );

    // The room's setpoint.
    let setpoint = format!("room:{ROOM}:setpoint");
    assert_eq!(name(&h, &setpoint), "Vardagsrum sensor setpoint");
    assert_eq!(h.number(&setpoint), Some(21.5));

    // Status: battery in percent for battery nodes only, signal, connectivity.
    assert_eq!(h.number(&format!("{SENSOR}:battery")), Some(86.0));
    assert!(!h.entities.contains_key(&format!("{CONTROLLER}:battery")));
    assert_eq!(h.number(&format!("{SENSOR}:signal")), Some(75.0));
    assert!(h.entities[&format!("{SENSOR}:signal")].diagnostic);
    assert_eq!(on(&h, &format!("{SENSOR}:connected")), Some(true));
    assert!(!h.entities.contains_key(&format!("{GATEWAY}:signal")));

    // The gateway being online, from `GET /tunes/{tune}`, on the gateway's device.
    let online = format!("tune:{TUNE}:online");
    assert_eq!(on(&h, &online), Some(true));
    assert_eq!(
        h.entities[&online].device.as_ref().map(|d| d.key.clone()),
        Some(format!("node:{GATEWAY}"))
    );

    // A type that could not go into a URL safely is skipped; the internal node's 403 is no error.
    assert!(!h.entities.keys().any(|k| k.contains("bad")));
    assert!(!h.actions.iter().any(|a| matches!(a, Action::Fail { .. })));
}

#[test]
fn logs_the_tree() {
    let (h, _) = started();
    let log = log(&h);
    assert!(
        log.contains("Ngenic account: 1 Tune system, 1 used ([x])"),
        "{log}"
    );
    // Named from `GET /tunes/{tune}`, though the list has only UUIDs.
    assert!(
        log.contains(&format!("\n[x] Villa Rosebud  {TUNE}  online")),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "\n    [x] Ngenic gateway  {GATEWAY}  no measurements"
        )),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "\n        [x] Ngenic controller  {CONTROLLER}  temperature_C, control_value_C"
        )),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "\n        [x] Vardagsrum sensor  {SENSOR}  temperature_C, humidity_relative_percent, \
             target_temperature_C  (room Vardagsrum, setpoint 21.5 °C)"
        )),
        "{log}"
    );
}

#[test]
fn polls_every_interval_without_adding_entities_again() {
    let (mut h, _) = started();
    let entities = adds(&h);
    assert_eq!(h.timers.get(&1).copied(), Some(h.now_ms + 300_000));

    h.advance(300_000);
    let reqs = serve_with(&mut h, |p| {
        if p.ends_with(&format!("{SENSOR}/latest?type=temperature_C")) {
            (200, json!({"hasValue": true, "value": 22.5}))
        } else {
            api(p)
        }
    });
    // Polling only: no discovery requests.
    assert!(reqs.iter().all(|r| !r.url.ends_with("/types")
        && !r.url.ends_with("/gateway/nodes")
        && !r.url.contains("page=")));
    assert_eq!(h.number(&format!("{SENSOR}:temperature_C")), Some(22.5));
    assert_eq!(adds(&h), entities);
}

#[test]
fn rediscovers_every_six_hours() {
    let (mut h, _) = started();
    let entities = adds(&h);
    let mut found = false;
    for _ in 0..(6 * 12) {
        h.advance(300_000);
        let reqs = serve(&mut h);
        found |= reqs.iter().any(|r| r.url.ends_with("/gateway/nodes"));
    }
    assert!(found);
    assert_eq!(adds(&h), entities);
    assert_eq!(h.number(&format!("{SENSOR}:temperature_C")), Some(21.875));
}

#[test]
fn every_tune_is_used_by_default_and_names_say_which() {
    let (h, _) = run(json!({"token": TOKEN}), both);
    assert_eq!(
        name(&h, &format!("{CONTROLLER}:temperature_C")),
        "Villa Rosebud outdoor temperature"
    );
    assert_eq!(
        name(&h, &format!("{CABIN_SENSOR}:temperature_C")),
        "Sommarstuga Stuga sensor temperature"
    );
    assert_eq!(
        h.number(&format!("{CABIN_SENSOR}:temperature_C")),
        Some(7.5)
    );
    assert_eq!(on(&h, &format!("tune:{CABIN}:online")), Some(false));
}

#[test]
fn tunes_can_be_chosen_by_uuid_or_prefix() {
    for choice in [
        json!([TUNE.to_uppercase()]),
        json!(["f453152b"]),
        json!(TUNE),
    ] {
        let (h, reqs) = run(json!({"token": TOKEN, "tunes": choice}), both);
        // The other Tune is listed, not read.
        assert!(
            reqs.iter().all(|r| !r.url.contains(CABIN)),
            "{choice}: {reqs:?}"
        );
        assert!(!h.entities.keys().any(|k| k.contains(CABIN_SENSOR)));
        // One Tune in use: names without the Tune's name.
        assert_eq!(
            name(&h, &format!("{CONTROLLER}:temperature_C")),
            "Outdoor temperature"
        );
        let log = log(&h);
        assert!(log.contains("2 Tune systems, 1 used"), "{log}");
        assert!(
            log.contains(&format!(
                "[ ] Tune a453152b  {CABIN}  (not read; `enbygg list ngenic` shows its nodes)"
            )),
            "{log}"
        );
    }
    // The first version's `tune = "…"` still works.
    let (h, _) = run(json!({"token": TOKEN, "tune": CABIN}), both);
    assert!(
        h.entities
            .contains_key(&format!("{CABIN_SENSOR}:temperature_C"))
    );
    assert!(!h.entities.contains_key(&format!("{SENSOR}:temperature_C")));
}

#[test]
fn nodes_can_be_chosen() {
    let (mut h, _) = run(json!({"token": TOKEN, "nodes": [SENSOR]}), api);
    let keys: Vec<&String> = h.entities.keys().collect();
    assert!(h.entities.contains_key(&format!("{SENSOR}:temperature_C")));
    assert!(h.entities.contains_key(&format!("{SENSOR}:battery")));
    assert!(h.entities.contains_key(&format!("room:{ROOM}:setpoint")));
    assert!(!keys.iter().any(|k| k.starts_with(CONTROLLER)), "{keys:?}");
    assert!(h.entities.contains_key(&format!("tune:{TUNE}:online")));
    let log = log(&h);
    assert!(
        log.contains(&format!("[ ] Ngenic controller  {CONTROLLER}")),
        "{log}"
    );
    assert!(
        log.contains(&format!("[x] Vardagsrum sensor  {SENSOR}")),
        "{log}"
    );

    // The controller is not polled either.
    h.advance(300_000);
    let reqs = serve(&mut h);
    assert!(
        reqs.iter()
            .all(|r| !r.url.contains(&format!("{CONTROLLER}/latest")))
    );
    assert!(
        reqs.iter()
            .any(|r| r.url.contains(&format!("{SENSOR}/latest")))
    );
}

#[test]
fn unknown_or_malformed_choices_are_reported() {
    let (h, _) = run(
        json!({"token": TOKEN, "tunes": [TUNE, "00000000-0000-0000-0000-000000000000"],
               "nodes": ["11111111", SENSOR, "abc", "not a uuid!"]}),
        api,
    );
    let log = log(&h);
    assert!(
        log.contains(
            "`tunes`: no Tune system 00000000-0000-0000-0000-000000000000 on this Ngenic account"
        ),
        "{log}"
    );
    assert!(
        log.contains("`nodes`: no node 11111111 in the chosen Tune systems"),
        "{log}"
    );
    assert!(log.contains("`nodes`: abc is not a UUID"), "{log}");
    assert!(log.contains("`nodes`: not a uuid! is not a UUID"), "{log}");
    // The valid choices still work.
    assert_eq!(h.number(&format!("{SENSOR}:temperature_C")), Some(21.875));

    let (h, _) = run(
        json!({"token": TOKEN, "tunes": ["00000000-0000-0000-0000-000000000000"]}),
        api,
    );
    assert!(log_has(
        &h,
        "none of the Tune systems in `tunes` is on this Ngenic account"
    ));
    assert!(h.entities.is_empty());
}

#[test]
fn listing_reads_every_tune_and_stops() {
    let (h, reqs) = run(json!({"token": TOKEN, "tunes": [TUNE], "list": true}), both);
    // Every Tune is read, even one not chosen; nothing is polled or added.
    assert!(
        reqs.iter()
            .any(|r| r.url.ends_with(&format!("{CABIN}/gateway/nodes")))
    );
    assert!(!reqs.iter().any(|r| r.url.contains("/latest")));
    assert!(h.entities.is_empty());
    assert!(h.timers.is_empty());
    assert!(!h.actions.iter().any(|a| matches!(a, Action::Fail { .. })));

    let log = log(&h);
    assert!(
        log.contains(&format!("[ ] Sommarstuga  {CABIN}  offline")),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "        [ ] Stuga sensor  {CABIN_SENSOR}  temperature_C  (room Stuga, setpoint 8 °C)"
        )),
        "{log}"
    );
    assert!(
        log.contains(&format!("tunes = [\"{TUNE}\", \"{CABIN}\"]")),
        "{log}"
    );
    // Every node that lists measurements, in tree order; not the gateway, which lists none.
    let nodes = log.lines().find(|l| l.starts_with("nodes = [")).unwrap();
    assert!(
        nodes.starts_with(&format!("nodes = [\"{CONTROLLER}\", \"{SENSOR}\", ")),
        "{nodes}"
    );
    assert!(nodes.ends_with(&format!("\"{CABIN_SENSOR}\"]")), "{nodes}");
    assert!(!nodes.contains(GATEWAY));
}

#[test]
fn listing_stops_on_errors_instead_of_retrying() {
    let (h, _) = run(json!({"token": TOKEN, "list": true}), |_| (500, json!({})));
    assert!(matches!(h.actions.last(), Some(Action::Fail { message }) if message.contains("500")));
    assert!(h.timers.is_empty());
}

#[test]
fn reads_every_page_of_tunes() {
    let many: Vec<String> = (0..150)
        .map(|i| format!("{i:08x}-0000-4000-8000-000000000000"))
        .collect();
    let pages = move |p: &str| {
        let q = p.strip_prefix(API).unwrap_or(p);
        let page = |ids: &[String]| {
            (
                200,
                Value::Array(ids.iter().map(|id| json!({"tuneUuid": id})).collect()),
            )
        };
        match q {
            "/tunes?page=0&pageSize=100" => page(&many[..100]),
            "/tunes?page=1&pageSize=100" => {
                let mut rest = many[100..].to_vec();
                rest.push(TUNE.to_string());
                page(&rest)
            }
            _ => api(p),
        }
    };
    let (h, reqs) = run(json!({"token": TOKEN, "tunes": [TUNE]}), pages);
    assert!(reqs.iter().any(|r| r.url.ends_with("page=1&pageSize=100")));
    assert!(log(&h).contains("151 Tune systems, 1 used"));
    assert_eq!(h.number(&format!("{SENSOR}:temperature_C")), Some(21.875));
}

#[test]
fn a_node_listed_twice_is_shown_once() {
    // The API description's own example nests the same UUID inside itself.
    let (h, _) = run(json!({"token": TOKEN}), |p| {
        if p.ends_with("/gateway/nodes") {
            (
                200,
                json!([node(
                    GATEWAY,
                    2,
                    2,
                    json!([node(GATEWAY, 2, 2, json!([node(SENSOR, 0, 0, json!([]))]))])
                )]),
            )
        } else {
            api(p)
        }
    });
    let log = log(&h);
    assert_eq!(
        log.matches(&format!("Ngenic gateway  {GATEWAY}")).count(),
        1,
        "{log}"
    );
    assert!(
        log.contains(&format!("        [x] Vardagsrum sensor  {SENSOR}")),
        "{log}"
    );
}

#[test]
fn interval_is_configurable_but_not_below_a_minute() {
    let (h, _) = run(json!({"token": TOKEN, "interval": 10}), api);
    assert_eq!(h.timers.get(&1).copied(), Some(h.now_ms + 60_000));
}

#[test]
fn without_a_token_it_stops_and_says_why() {
    let mut h = H::new();
    h.start(json!({"use": "ngenic"}));
    assert!(
        matches!(h.actions.last(), Some(Action::Fail { message }) if message.contains("token"))
    );
    assert!(!h.actions.iter().any(|a| matches!(a, Action::Http { .. })));
}

#[test]
fn a_refused_token_stops_the_plugin() {
    let (h, _) = run(json!({"token": "wrong"}), |_| {
        (401, json!({"title": "Unauthorized"}))
    });
    assert!(
        h.actions.iter().any(
            |a| matches!(a, Action::Fail { message } if message.contains("developer.ngenic.se"))
        )
    );
    assert!(h.timers.is_empty());
}

#[test]
fn rate_limit_pauses_and_carries_on() {
    let (mut h, _) = started();
    h.advance(300_000);
    let refused = std::cell::Cell::new(false);
    let reqs = serve_timed(&mut h, |p| {
        // Ngenic says "too many" once, at the room status.
        if p.ends_with("/nodestatus") && !refused.replace(true) {
            (429, json!("Too many requests in a short period of time"))
        } else {
            api(p)
        }
    });
    assert_eq!(h.messages().iter().filter(|m| m.contains("429")).count(), 1);
    // The same request again a minute later, and the round went on: nothing unavailable.
    let status: Vec<i64> = reqs
        .iter()
        .filter(|(_, r)| r.url.ends_with("/nodestatus"))
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(status.len(), 2);
    assert_eq!(status[1] - status[0], 60_000);
    assert!(reqs.iter().any(|(_, r)| r.url.contains("/latest")));
    assert_eq!(h.number(&format!("{SENSOR}:temperature_C")), Some(21.875));
    assert_eq!(h.timers.get(&1).copied(), Some(h.now_ms + 300_000));
}

#[test]
fn requests_are_spaced_two_seconds_apart() {
    let mut h = H::new();
    h.start(json!({"token": TOKEN}));
    let reqs = serve_timed(&mut h, api);
    assert!(reqs.len() > 20);
    for pair in reqs.windows(2) {
        assert!(
            pair[1].0 - pair[0].0 >= 2_000,
            "{} → {}",
            pair[0].1.url,
            pair[1].1.url
        );
    }
    // At most 30 in any minute: Ngenic allows 40, shared with the Ngenic app.
    for (i, (t, _)) in reqs.iter().enumerate() {
        let in_minute = reqs[i..].iter().take_while(|(u, _)| u - t < 60_000).count();
        assert!(in_minute <= 30);
    }
}

#[test]
fn tracks_become_sensors_only_for_what_they_measure() {
    let (h, _) = started();
    // Named by what the Track reads; the two on HAN ports apart by their UUIDs.
    assert_eq!(
        name(&h, &format!("{TRACK_HEAT}:power_kW")),
        "Ngenic Track heat power"
    );
    assert_eq!(
        name(&h, &format!("{TRACK_EL}:power_kW")),
        "Ngenic Track electricity 3c9d5e72 power"
    );
    assert_eq!(
        name(&h, &format!("{TRACK_EL2}:power_kW")),
        "Ngenic Track electricity 9e1f7a40 power"
    );
    let model = |n: &str| {
        h.entities[&format!("{n}:power_kW")]
            .device
            .as_ref()
            .and_then(|d| d.model.clone())
    };
    assert_eq!(model(TRACK_HEAT).as_deref(), Some("Track (optical, heat)"));
    assert_eq!(model(TRACK_EL).as_deref(), Some("Track (HAN)"));
    assert_eq!(h.number(&format!("{TRACK_HEAT}:power_kW")), Some(1.2));
    assert_eq!(h.number(&format!("{TRACK_EL}:L1_current_A")), Some(4.2));
    // A value of 0 is a value.
    assert_eq!(
        h.number(&format!("{TRACK_EL}:produced_power_kW")),
        Some(0.0)
    );

    // Of 13 listed types: sensors only for those with values.
    let of = |n: &str| h.entities.keys().filter(|k| k.starts_with(n)).count();
    // power, connected? (no status in the fake for Tracks) — measurements only:
    // power + energy; power, produced power, L1 current, energy and produced energy; …
    assert_eq!(of(TRACK_HEAT), 2);
    assert_eq!(of(TRACK_EL), 5);
    assert_eq!(of(TRACK_EL2), 2);
    // A device of a type the API description does not list, with no data: nothing.
    assert_eq!(of(ODD), 0);
    let log = log(&h);
    assert!(log.contains(&format!("[x] Ngenic device  {ODD}")), "{log}");
    assert!(!h.actions.iter().any(|a| matches!(a, Action::Fail { .. })));
}

#[test]
fn polls_only_types_with_values_and_retries_the_rest_after_rediscovery() {
    let (mut h, first) = started();
    // The first poll after discovery tried every type once...
    let tried = |reqs: &[HttpRequest], n: &str| {
        reqs.iter()
            .filter(|r| r.url.contains(&format!("{n}/latest")))
            .count()
    };
    // (energy is read as history, not with `latest`)
    assert_eq!(tried(&first, TRACK_HEAT), TRACK_TYPES.len() - 2);

    // ...then only those with values.
    h.advance(300_000);
    let next = serve(&mut h);
    assert_eq!(tried(&next, TRACK_HEAT), 1);
    assert_eq!(tried(&next, TRACK_EL), 3);
    assert_eq!(tried(&next, ODD), 0);
    assert!(
        !next
            .iter()
            .any(|r| r.url.contains("latest?type=energy_kWH"))
    );
    assert!(
        next.iter()
            .any(|r| r.url.contains(&format!("{TRACK_HEAT}?type=energy_kWH&")))
    );
    // The heat Track produces nothing: not asked again.
    assert!(!next.iter().any(|r| {
        r.url
            .contains(&format!("{TRACK_HEAT}?type=produced_energy_kWH"))
    }));
    assert!(!next.iter().any(|r| r.url.contains("control_value_C")));

    // After rediscovery the empty ones are tried again.
    let mut again = Vec::new();
    for _ in 0..(6 * 12) {
        h.advance(300_000);
        again.extend(serve(&mut h));
    }
    assert!(tried(&again, ODD) > 0);
    assert!(again.iter().any(|r| {
        r.url
            .contains(&format!("{CONTROLLER}/latest?type=control_value_C"))
    }));
    assert!(
        !again
            .iter()
            .any(|r| r.url.contains("latest?type=energy_kWH"))
    );
}

/// What the fake's counter for `kWh` an hour should show: every hour from the one 3 hours
/// before the first poll, the current one included.
fn expected(h: &H, first: i64, kwh: f64) -> f64 {
    let hours = (crate::hour(h.now_ms) - first) / crate::HOUR_MS + 1;
    kwh * hours as f64
}

#[test]
fn tracks_count_energy_for_the_energy_dashboard() {
    let (mut h, _) = started();
    let first = crate::hour(h.now_ms) - 3 * crate::HOUR_MS;
    let heat = format!("{TRACK_HEAT}:energy_kWH");
    let el = format!("{TRACK_EL}:energy_kWH");
    let produced = format!("{TRACK_EL}:produced_energy_kWH");
    assert_eq!(name(&h, &heat), "Ngenic Track heat energy");
    assert_eq!(
        name(&h, &produced),
        "Ngenic Track electricity 3c9d5e72 produced energy"
    );
    assert!(matches!(
        &h.entities[&el].kind,
        Kind::Sensor { unit: Some(u), device_class: Some(c), state_class: Some(StateClass::TotalIncreasing), .. }
            if u == "kWh" && c == "energy"
    ));
    assert_eq!(h.number(&heat), Some(expected(&h, first, 3.0)));
    assert_eq!(h.number(&el), Some(expected(&h, first, 1.5)));
    assert_eq!(h.number(&produced), Some(0.0));
    // No data: no counter.
    assert!(
        !h.entities
            .contains_key(&format!("{TRACK_HEAT}:produced_energy_kWH"))
    );
    assert!(!h.entities.contains_key(&format!("{ODD}:energy_kWH")));

    // A day of polls: the counter only grows, hour by hour, and asks for a few hours at most.
    let mut last = 0.0;
    for _ in 0..(24 * 12) {
        h.advance(300_000);
        for r in serve(&mut h) {
            if let Some(from) = r.url.split("from=").nth(1) {
                let from = crate::parse_utc(&from[..20]).unwrap();
                assert!(h.now_ms - from <= 5 * crate::HOUR_MS, "{}", r.url);
            }
        }
        let now = h.number(&heat).unwrap();
        assert!(now >= last);
        last = now;
    }
    assert_eq!(h.number(&heat), Some(expected(&h, first, 3.0)));
    assert_eq!(h.number(&el), Some(expected(&h, first, 1.5)));
    assert_eq!(
        h.number(&format!("{TRACK_EL2}:energy_kWH")),
        Some(expected(&h, first, 0.5))
    );
}

#[test]
fn energy_counters_survive_a_restart() {
    let (mut h, _) = started();
    let first = crate::hour(h.now_ms) - 3 * crate::HOUR_MS;
    for _ in 0..(10 * 12) {
        h.advance(300_000);
        serve(&mut h);
    }
    let heat = format!("{TRACK_HEAT}:energy_kWH");
    let before = h.number(&heat).unwrap();
    let stored = h.stored.clone();
    assert!(
        stored.as_ref().unwrap()["energy"][&heat]["total"]
            .as_f64()
            .unwrap()
            > 0.0
    );

    // enbygg was down for two hours: the counter carries on, those hours included.
    let mut again = H::new();
    again.now_ms = h.now_ms + 2 * crate::HOUR_MS;
    again.stored = stored;
    again.start(json!({"use": "ngenic", "token": TOKEN}));
    serve(&mut again);
    let after = again.number(&heat).unwrap();
    assert!(after > before);
    assert_eq!(after, expected(&again, first, 3.0));
}

#[test]
fn utc_times_round_trip() {
    assert_eq!(crate::iso(1_700_000_000_000), "2023-11-14T22:13:20Z");
    assert_eq!(crate::iso(0), "1970-01-01T00:00:00Z");
    assert_eq!(
        crate::parse_utc("2024-02-29T23:59:59Z"),
        Some(1_709_251_199_000)
    );
    for ms in [0, 951_782_400_000, 1_709_251_199_000, 1_798_761_600_000] {
        assert_eq!(crate::parse_utc(&crate::iso(ms)), Some(ms));
    }
    assert_eq!(
        crate::parse_utc("2026-12-01T00:00:00 Europe/Stockholm"),
        None
    );
    assert_eq!(crate::hour(1_700_000_000_000), 1_699_999_200_000);
}

#[test]
fn network_errors_back_off_then_recover() {
    let mut h = H::new();
    h.start(json!({"token": TOKEN}));
    let (id, _) = waiting(&h).unwrap();
    h.send(Event::Response {
        request: id,
        result: Err(NetError::new(
            ErrorKind::Io,
            "app.ngenic.se:443: connection refused",
        )),
    });
    assert_eq!(h.timers.get(&1).copied(), Some(h.now_ms + 30_000));
    assert_eq!(
        h.messages()
            .iter()
            .filter(|m| m.contains("refused"))
            .count(),
        1
    );

    h.advance(30_000);
    serve(&mut h);
    assert_eq!(h.number(&format!("{SENSOR}:temperature_C")), Some(21.875));
}

#[test]
fn unknown_measurement_types_get_a_unit_from_their_name() {
    let e = crate::measurement("k", "supply_temperature_C", "Ngenic Track", false, None);
    assert_eq!(e.name, "Ngenic Track supply temperature");
    assert!(
        matches!(&e.kind, Kind::Sensor { unit: Some(u), device_class: Some(c), .. } if u == "°C" && c == "temperature")
    );
    let e = crate::measurement("k", "flow", "Ngenic Track", false, None);
    assert!(matches!(
        &e.kind,
        Kind::Sensor {
            unit: None,
            precision: Some(2),
            ..
        }
    ));
    // As a real heat Track reports them.
    let e = crate::measurement("k", "flow_litre_per_hour", "Ngenic Track heat", false, None);
    assert_eq!(e.name, "Ngenic Track heat flow");
    assert!(
        matches!(&e.kind, Kind::Sensor { unit: Some(u), device_class: Some(c), precision: Some(0), .. } if u == "L/h" && c == "volume_flow_rate")
    );
    let e = crate::measurement("k", "L1_current_A", "Ngenic Track electricity", false, None);
    assert_eq!(e.name, "Ngenic Track electricity L1 current");
    assert!(matches!(
        &e.kind,
        Kind::Sensor {
            precision: Some(1),
            ..
        }
    ));
    let e = crate::measurement(
        "k",
        "inlet_flow_temperature_C",
        "Ngenic Track heat",
        false,
        None,
    );
    assert!(matches!(
        &e.kind,
        Kind::Sensor {
            precision: Some(1),
            ..
        }
    ));
}

#[test]
fn energy_does_not_go_down_after_a_restart_whatever_the_first_reply() {
    let (mut h, _) = started();
    for _ in 0..(5 * 12) {
        h.advance(300_000);
        serve(&mut h);
    }
    let heat = format!("{TRACK_HEAT}:energy_kWH");
    let before = h.number(&heat).unwrap();
    let stored = h.stored.clone().unwrap();
    // What was shown is kept, the recent (not yet settled) hours included.
    assert_eq!(stored["energy"][&heat]["shown"].as_f64(), Some(before));
    assert!(stored["energy"][&heat]["total"].as_f64().unwrap() < before);

    // The first energy reply after the restart has nothing (204), or a 404.
    for status in [204, 404] {
        let mut again = H::new();
        again.now_ms = h.now_ms;
        again.stored = Some(stored.clone());
        again.start(json!({"use": "ngenic", "token": TOKEN}));
        serve_with(&mut again, |p| {
            if p.contains("&period=PT1H") {
                (status, Value::Null)
            } else {
                api(p)
            }
        });
        assert_eq!(again.number(&heat), Some(before), "HTTP {status}");
    }
}

#[test]
fn a_400_for_a_measurement_with_values_makes_it_unavailable_not_dead() {
    let (mut h, _) = started();
    let power = format!("{TRACK_EL}:power_kW");
    let energy = format!("{TRACK_EL}:energy_kWH");
    assert_eq!(h.number(&power), Some(10.9));
    let refusing = |p: &str| {
        if p.contains(&format!("{TRACK_EL}/latest?type=power_kW"))
            || p.contains(&format!("{TRACK_EL}?type=energy_kWH"))
        {
            (400, json!("Bad request"))
        } else {
            api(p)
        }
    };
    h.advance(300_000);
    serve_with(&mut h, refusing);
    assert_eq!(h.state(&power), None, "unavailable, not frozen");
    assert_eq!(h.state(&energy), None);
    // Still asked, and back with the next good reply.
    h.advance(300_000);
    let reqs = serve(&mut h);
    assert!(
        reqs.iter()
            .any(|r| r.url.contains(&format!("{TRACK_EL}/latest?type=power_kW")))
    );
    assert_eq!(h.number(&power), Some(10.9));
    assert!(h.number(&energy).unwrap() > 0.0);
}

#[test]
fn a_refused_type_without_values_is_asked_again_after_rediscovery() {
    let asked = |reqs: &[HttpRequest]| {
        reqs.iter()
            .filter(|r| r.url.contains(&format!("{TRACK_EL}/latest?type=power_kW")))
            .count()
    };
    // A Track whose power the API refuses from the start: dead until the next discovery.
    let refusing = |p: &str| {
        if p.contains(&format!("{TRACK_EL}/latest?type=power_kW")) {
            (400, json!("not supported"))
        } else {
            api(p)
        }
    };
    let mut h = H::new();
    h.start(json!({"use": "ngenic", "token": TOKEN}));
    serve_with(&mut h, refusing);
    h.advance(300_000);
    assert_eq!(asked(&serve(&mut h)), 0);
    let mut later = Vec::new();
    for _ in 0..(6 * 12) {
        h.advance(300_000);
        later.extend(serve(&mut h));
    }
    assert!(asked(&later) > 0);
    assert_eq!(h.number(&format!("{TRACK_EL}:power_kW")), Some(10.9));
}

#[test]
fn a_passing_403_on_a_nodes_types_keeps_them() {
    let (mut h, _) = started();
    let types = format!("{SENSOR}/types");
    let mut last = Vec::new();
    // Through a rediscovery where the sensor's types answer 403.
    for _ in 0..(6 * 12 + 1) {
        h.advance(300_000);
        last = serve_with(&mut h, |p| {
            if p.ends_with(&types) {
                (403, Value::Null)
            } else {
                api(p)
            }
        });
    }
    assert!(last.iter().any(|r| {
        r.url
            .contains(&format!("{SENSOR}/latest?type=temperature_C"))
    }));
    assert_eq!(h.number(&format!("{SENSOR}:temperature_C")), Some(21.875));
}

#[test]
fn with_no_tune_chosen_it_warns_once_and_looks_again_next_interval() {
    let (mut h, reqs) = run(
        json!({"token": TOKEN, "tunes": ["00000000-0000-4000-8000-000000000000"]}),
        api,
    );
    assert_eq!(reqs.len(), 1);
    assert!(log_has(&h, "none of the Tune systems in `tunes`"));
    assert!(!log_has(&h, "reachable again"), "{}", log(&h));
    assert_eq!(h.timers.get(&1).copied(), Some(h.now_ms + 300_000));
    // The next round lists the account again, not a poll of nothing six hours later.
    h.advance(300_000);
    let next = serve(&mut h);
    assert!(next[0].url.ends_with("/tunes?page=0&pageSize=100"));
}

#[test]
fn paging_stops_when_a_page_brings_nothing_new() {
    let mut many: Vec<String> = (0..99)
        .map(|i| format!("{i:08x}-0000-4000-8000-000000000000"))
        .collect();
    many.push(TUNE.to_string());
    // An API that ignores `page`: always the same full page.
    let same = move |p: &str| {
        let q = p.strip_prefix(API).unwrap_or(p);
        if q.starts_with("/tunes?page=") {
            (
                200,
                Value::Array(many.iter().map(|id| json!({"tuneUuid": id})).collect()),
            )
        } else {
            api(p)
        }
    };
    let (h, reqs) = run(json!({"token": TOKEN, "tunes": [TUNE]}), same);
    let pages = reqs
        .iter()
        .filter(|r| r.url.contains("/tunes?page="))
        .count();
    assert_eq!(pages, 2);
    assert!(log(&h).contains("100 Tune systems, 1 used"));
}
