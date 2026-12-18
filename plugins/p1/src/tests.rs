#![allow(clippy::unwrap_used)]

use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, EntityState, ErrorKind, Event, Kind, NetError, StateClass};
use serde_json::json;

use super::*;

/// A Swedish-style ESMR 5 telegram with a correct CRC.
fn telegram(import_kw: &str, export_kw: &str) -> Vec<u8> {
    let lines = [
        "0-0:1.0.0(231218120000W)".to_string(),
        "1-0:1.8.0(00006678.394*kWh)".into(),
        "1-0:2.8.0(00000012.500*kWh)".into(),
        format!("1-0:1.7.0({import_kw}*kW)"),
        format!("1-0:2.7.0({export_kw}*kW)"),
        "1-0:21.7.0(0000.800*kW)".into(),
        "1-0:32.7.0(230.1*V)".into(),
        "1-0:31.7.0(003.5*A)".into(),
        "0-0:96.14.0(0002)".into(),
        "0-1:24.1.0(003)".into(),
        "0-1:24.2.1(231218115500W)(01234.567*m3)".into(),
    ];
    let mut body = String::from("/ELL5\\253833635_A\r\n\r\n");
    for l in &lines {
        body.push_str(l);
        body.push_str("\r\n");
    }
    body.push('!');
    format!("{body}{:04X}\r\n", dsmr::crc16(body.as_bytes())).into_bytes()
}

fn started() -> Harness<P1> {
    let mut h = Harness::<P1>::new();
    let actions = h.start(json!({"host": "10.0.0.9"})).to_vec();
    assert!(actions.contains(&Action::Connect {
        conn: CONN,
        host: "10.0.0.9".into(),
        port: 23,
        tls: None
    }));
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    h
}

#[test]
fn telegram_becomes_sensors() {
    let mut h = started();
    let t = telegram("0001.234", "0000.000");
    // Arrives in two reads.
    h.send(Event::Received {
        conn: CONN,
        data: t[..100].to_vec(),
    });
    assert!(h.entities.is_empty());
    h.send(Event::Received {
        conn: CONN,
        data: t[100..].to_vec(),
    });

    assert_eq!(h.number("energy_import"), Some(6678.394));
    assert_eq!(h.number("power_import"), Some(1.234));
    assert_eq!(h.number("power"), Some(1.234));
    assert_eq!(h.number("voltage_l1"), Some(230.1));
    assert_eq!(h.number("current_l1"), Some(3.5));
    assert_eq!(h.number("gas"), Some(1234.567));
    assert_eq!(
        h.state("tariff"),
        Some(&EntityState::Text {
            value: Some("2".into())
        })
    );

    let e = &h.entities["energy_import"];
    assert_eq!(e.name, "Energy import");
    assert_eq!(
        e.kind,
        Kind::Sensor {
            device_class: Some("energy".into()),
            unit: Some("kWh".into()),
            state_class: Some(StateClass::TotalIncreasing),
            precision: Some(3),
        }
    );
    let Kind::Sensor {
        unit, device_class, ..
    } = &h.entities["gas"].kind
    else {
        panic!()
    };
    assert_eq!(
        (unit.as_deref(), device_class.as_deref()),
        (Some("m³"), Some("gas"))
    );
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("reading meter ELL5"))
    );

    // Exporting solar: net power goes negative; entities are not added twice.
    let n = h.entities.len();
    let adds_before = h
        .actions
        .iter()
        .filter(|a| matches!(a, Action::AddEntity { .. }))
        .count();
    h.send(Event::Received {
        conn: CONN,
        data: telegram("0000.000", "0002.500"),
    });
    assert_eq!(h.number("power"), Some(-2.5));
    assert_eq!(h.entities.len(), n);
    let adds_after = h
        .actions
        .iter()
        .filter(|a| matches!(a, Action::AddEntity { .. }))
        .count();
    assert_eq!(adds_before, adds_after);
}

#[test]
fn corrupted_telegram_is_skipped() {
    let mut h = started();
    h.send(Event::Received {
        conn: CONN,
        data: telegram("0001.000", "0000.000"),
    });
    let mut bad = telegram("0009.000", "0000.000");
    // Corrupt one digit without fixing the CRC.
    let i = bad.windows(8).position(|w| w == b"0009.000").unwrap();
    bad[i + 3] = b'8';
    h.send(Event::Received {
        conn: CONN,
        data: bad,
    });
    assert_eq!(h.number("power_import"), Some(1.0));
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("failed its checksum"))
    );
}

#[test]
fn reconnects_with_backoff_and_watchdog() {
    let mut h = started();
    h.send(Event::Received {
        conn: CONN,
        data: telegram("0001.000", "0000.000"),
    });
    h.take();

    h.send(Event::Closed {
        conn: CONN,
        error: Some(NetError::new(ErrorKind::Io, "connection reset")),
    });
    assert_eq!(h.state("power"), None, "unavailable while disconnected");
    assert_eq!(h.timers.get(&T_RECONNECT), Some(&(h.now_ms + 1_000)));
    h.advance(1_000);
    assert!(h.take().iter().any(|a| matches!(a, Action::Connect { .. })));

    // Still failing: backoff doubles.
    h.send(Event::Closed {
        conn: CONN,
        error: Some(NetError::new(ErrorKind::Io, "refused")),
    });
    assert_eq!(h.timers.get(&T_RECONNECT), Some(&(h.now_ms + 2_000)));
    h.advance(2_000);
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    h.take();

    // Connected but silent: the watchdog closes and reconnects.
    h.advance(SILENCE_MS + WATCHDOG_MS as i64);
    let acts = h.take();
    assert!(acts.contains(&Action::Close { conn: CONN }));
    assert!(
        acts.iter()
            .any(|a| matches!(a, Action::Log { message, .. } if message.contains("no telegram")))
    );
}

#[test]
fn config_errors_are_clear() {
    let mut h = Harness::<P1>::new();
    h.start(json!({}));
    assert!(h.messages()[0].contains("set `host`"));
    let mut h = Harness::<P1>::new();
    h.start(json!({"host": "x", "port": 70000}));
    assert!(h.messages()[0].contains("`port` must be"));
    // A stopped plugin ignores everything else.
    assert!(h.send(Event::Timer { id: T_WATCHDOG }).is_empty());
}

#[test]
fn custom_port_and_name_prefix() {
    let mut h = Harness::<P1>::new();
    h.start(json!({"host": "p1.local", "port": 2001, "name": "Meter"}));
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Connect { port: 2001, .. }))
    );
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    h.send(Event::Received {
        conn: CONN,
        data: telegram("0001.000", "0000.000"),
    });
    assert_eq!(h.entities["power"].name, "Meter Power");
}
