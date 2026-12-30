//! The whole loop over a real broker: enbygg's built-in MQTT broker, a kernel, this crate, and
//! a node running the real node logic, each on its own TCP connection.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use enbygg_core::domains::switch::{self, Switch, SwitchHandle};
use enbygg_core::{Context, CoreConfig, EntityInfo, Hass, ServiceError, async_trait};
use enbygg_plc_node::protocol::node_key;
use enbygg_plc_node::{IoPoint, NodeConfig, Stored};
use parking_lot::Mutex;
use serde_json::{Map, Value as Json, json};
use tokio::sync::mpsc;

use crate::client::BrokerConfig;
use crate::drive::{self, Effect};
use crate::{PlcNodesConfig, master_key};

const ID: &str = "a0b1c2d3e4f5";

const PUMP: &str = "PROGRAM Pump
VAR level AT %IW0 : INT; pump AT %QX0.0 : BOOL; END_VAR
VAR_INPUT holiday : BOOL; {entity 'switch.holiday'} END_VAR
VAR_OUTPUT lamp : BOOL; {entity 'switch.lamp'} END_VAR
pump := level < 40;
lamp := pump AND NOT holiday;
END_PROGRAM";

struct TestSwitch(Mutex<Option<SwitchHandle>>);

#[async_trait]
impl Switch for TestSwitch {
    async fn turn_on(&self) -> Result<(), ServiceError> {
        if let Some(h) = &*self.0.lock() {
            h.update(Some(true));
        }
        Ok(())
    }
    async fn turn_off(&self) -> Result<(), ServiceError> {
        if let Some(h) = &*self.0.lock() {
            h.update(Some(false));
        }
        Ok(())
    }
}

fn add_switch(hass: &Hass, key: &str) {
    switch::add(hass, EntityInfo::new("test", key).name(key), |h| {
        h.update(Some(false));
        Arc::new(TestSwitch(Mutex::new(Some(h))))
    })
    .unwrap();
}

async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..200 {
        if let Some(v) = f() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

fn state(hass: &Hass, id: &str) -> Option<String> {
    hass.states().get(id).map(|s| s.state.clone())
}

async fn call(
    hass: &Hass,
    domain: &str,
    service: &str,
    data: Json,
) -> Result<Option<Json>, ServiceError> {
    let data: Map<String, Json> = data.as_object().cloned().unwrap();
    let respond = domain == "plc_nodes" && service != "command";
    hass.call_service(domain, service, data, Context::default(), respond)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_run_stop_and_calls_over_a_real_broker() {
    let broker = enbygg_mqtt_broker::Broker::start(enbygg_mqtt_broker::Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    })
    .await
    .unwrap();
    let port = broker.local_addr().port();
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("enbygg.plc_nodes");
    let hass = Hass::new(CoreConfig::default());
    add_switch(&hass, "holiday");
    add_switch(&hass, "lamp");
    let cfg = |id: &str| BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        client_id: id.into(),
    };
    crate::start(
        &hass,
        PlcNodesConfig {
            broker: cfg("enbygg"),
            storage: storage.clone(),
            modbus: vec![],
            firmware_dir: dir.path().join("firmware"),
            firmware_port: 0,
        },
    )
    .unwrap();

    // The node, with the key `enbygg plc-key` would print for it.
    let key = node_key(&master_key(&storage).unwrap(), ID);
    let (fx_tx, mut fx_rx) = mpsc::unbounded_channel();
    let node = NodeConfig {
        id: ID.into(),
        name: "Pump house".into(),
        board: "esp32s3".into(),
        firmware: "test".into(),
        io: vec![
            IoPoint::new("%IW0", "tank level", "ADC 1"),
            IoPoint::new("%QX0.0", "pump", "GPIO 12"),
        ],
        key: Some(key.to_vec()),
        bus: None,
        ..NodeConfig::default()
    };
    let pins = drive::spawn(
        cfg(ID),
        node,
        Stored::default(),
        vec![("%IW0".into(), 20.0)],
        fx_tx,
    );
    let pin_log = Arc::new(Mutex::new(Vec::<(String, f64)>::new()));
    let pl = pin_log.clone();
    tokio::spawn(async move {
        while let Some(fx) = fx_rx.recv().await {
            if let Effect::SetPin(a, v) = fx {
                pl.lock().push((a, v));
            }
        }
    });
    let pump = |log: &Arc<Mutex<Vec<(String, f64)>>>| {
        log.lock()
            .iter()
            .rev()
            .find(|(a, _)| a == "%QX0.0")
            .map(|p| p.1)
    };

    // It says hello and becomes a device with entities.
    until("the node's entities", || {
        state(&hass, "sensor.pump_house_plc").filter(|s| s == "no_program")
    })
    .await;
    assert_eq!(
        state(&hass, "switch.pump_house_program_running").as_deref(),
        Some("off")
    );

    // A program with a mistake is refused here, before anything is sent.
    let e = call(
        &hass,
        "plc_nodes",
        "deploy",
        json!({"node": "Pump house", "source": "PROGRAM P x := ; END_PROGRAM"}),
    )
    .await;
    assert!(e.is_err());
    // A node that hasn't connected yet gets its program when it does.
    let r = call(
        &hass,
        "plc_nodes",
        "deploy",
        json!({"node": "Garage", "source": PUMP}),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(r["waiting"].as_str().unwrap().contains("Garage"), "{r}");

    // Deploy: the node answers, runs, and drives its pump and enbygg's lamp.
    let r = call(
        &hass,
        "plc_nodes",
        "deploy",
        json!({"node": "Pump house", "name": "pump", "source": PUMP}),
    )
    .await
    .unwrap();
    assert!(r.unwrap()["hash"].is_string());
    until("the pump on", || {
        (pump(&pin_log) == Some(1.0)).then_some(())
    })
    .await;
    until("the lamp on", || {
        (state(&hass, "switch.lamp").as_deref() == Some("on")).then_some(())
    })
    .await;
    until("running", || {
        state(&hass, "sensor.pump_house_plc").filter(|s| s == "running")
    })
    .await;

    // enbygg's state reaches the node: on holiday, the lamp goes off.
    call(
        &hass,
        "switch",
        "turn_on",
        json!({"entity_id": "switch.holiday"}),
    )
    .await
    .unwrap();
    until("the lamp off", || {
        (state(&hass, "switch.lamp").as_deref() == Some("off")).then_some(())
    })
    .await;

    // The node's pins drive the program.
    pins.send(("%IW0".into(), 70.0)).unwrap();
    until("the pump off", || {
        (pump(&pin_log) == Some(0.0)).then_some(())
    })
    .await;
    pins.send(("%IW0".into(), 10.0)).unwrap();
    until("the pump on again", || {
        (pump(&pin_log) == Some(1.0)).then_some(())
    })
    .await;

    // The switch stops the program: outputs go safe.
    call(
        &hass,
        "switch",
        "turn_off",
        json!({"entity_id": "switch.pump_house_program_running"}),
    )
    .await
    .unwrap();
    until("stopped", || {
        state(&hass, "sensor.pump_house_plc").filter(|s| s == "stopped")
    })
    .await;
    assert_eq!(pump(&pin_log), Some(0.0));
    call(
        &hass,
        "switch",
        "turn_on",
        json!({"entity_id": "switch.pump_house_program_running"}),
    )
    .await
    .unwrap();
    until("the pump back on", || {
        (pump(&pin_log) == Some(1.0)).then_some(())
    })
    .await;

    // Live values for the PLC page.
    let mut monitor = Json::Null;
    for _ in 0..80 {
        let m = call(&hass, "plc_nodes", "monitor", json!({"node": ID}))
            .await
            .unwrap()
            .unwrap();
        if !m["monitor"].is_null() {
            monitor = m;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(monitor["monitor"]["io"]["%IW0"]["value"], 10.0, "{monitor}");

    // Forcing shows as a problem until released.
    call(
        &hass,
        "plc_nodes",
        "command",
        json!({"node": ID, "cmd": "force", "addr": "%QX0.0", "value": 0}),
    )
    .await
    .unwrap();
    until("the problem sensor", || {
        state(&hass, "binary_sensor.pump_house_problem").filter(|s| s == "on")
    })
    .await;
    call(
        &hass,
        "plc_nodes",
        "command",
        json!({"node": ID, "cmd": "release", "addr": "%QX0.0"}),
    )
    .await
    .unwrap();
    until("no problem", || {
        state(&hass, "binary_sensor.pump_house_problem").filter(|s| s == "off")
    })
    .await;

    let list = call(&hass, "plc_nodes", "list", json!({}))
        .await
        .unwrap()
        .unwrap();
    let pump_house = list
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == "Pump house")
        .unwrap();
    assert_eq!(pump_house["program"]["name"], "pump");
    assert_eq!(pump_house["deploy"]["state"], "deployed");

    // The Garage node connects now, and gets the program that was waiting for it.
    let garage = "0f0e0d0c0b0a";
    let (fx_tx, mut fx_rx) = mpsc::unbounded_channel();
    let config = NodeConfig {
        id: garage.into(),
        name: "Garage".into(),
        board: "esp32".into(),
        firmware: "test".into(),
        io: vec![
            IoPoint::new("%IW0", "level", "ADC 1"),
            IoPoint::new("%QX0.0", "pump", "GPIO 5"),
        ],
        key: Some(node_key(&master_key(&storage).unwrap(), garage).to_vec()),
        bus: None,
        ..NodeConfig::default()
    };
    let _pins = drive::spawn(
        cfg(garage),
        config,
        Stored::default(),
        vec![("%IW0".into(), 5.0)],
        fx_tx,
    );
    let mut on = false;
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_millis(25), fx_rx.recv()).await {
            Ok(Some(Effect::SetPin(a, v))) if a == "%QX0.0" && v == 1.0 => {
                on = true;
                break;
            }
            Ok(None) => break,
            _ => {}
        }
    }
    assert!(on, "the late node never ran its program");
    until("the garage deployed", || {
        state(&hass, "sensor.garage_plc").filter(|s| s == "running")
    })
    .await;
}

#[test]
fn the_master_key_is_kept_private() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("enbygg.plc_nodes");
    let a = master_key(&path).unwrap();
    assert_eq!(a.len(), 32);
    assert_eq!(master_key(&path).unwrap(), a);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

/// A Systemair VTC 700 on the node's RS-485 bus: holding registers by protocol address.
fn vtc700() -> (
    drive::SimBus,
    Arc<Mutex<std::collections::BTreeMap<u16, u16>>>,
) {
    use enbygg_modbus::{ServerRequest, pdu, rtu};
    let regs = Arc::new(Mutex::new(std::collections::BTreeMap::from([
        (100u16, 2u16),         // 101 fan level: Normal
        (213, 185),             // 214 supply air 18.5 °C
        (217, (-35i16) as u16), // 218 outdoor -3.5 °C
        (500, 5),               // 501 model: VTC 700
    ])));
    let r = regs.clone();
    let bus: drive::SimBus = Box::new(move |frame: &[u8]| {
        let Ok((unit, body)) = rtu::parse(frame) else {
            return Vec::new();
        };
        if unit != 1 {
            return Vec::new();
        }
        let f = pdu::request_function(body);
        let mut out = [0u8; 256];
        let n = match pdu::parse_request(body) {
            // Like a real unit, nothing from 900 up: reads that touch it are refused.
            Ok(ServerRequest::Read { address, count, .. }) if address + count > 900 => {
                pdu::encode_exception(f, enbygg_modbus::Exception(2), &mut out)
            }
            Ok(ServerRequest::Read { address, count, .. }) => {
                let g = r.lock();
                pdu::encode_registers(
                    f,
                    (address..address + count).map(|a| *g.get(&a).unwrap_or(&0)),
                    &mut out,
                )
            }
            Ok(ServerRequest::WriteRegister { address, value }) => {
                r.lock().insert(address, value);
                pdu::encode_write_ack(f, address, value, &mut out)
            }
            _ => pdu::encode_exception(f, enbygg_modbus::Exception(1), &mut out),
        }
        .unwrap();
        let mut reply = [0u8; 260];
        let len = rtu::encode(unit, &out[..n], &mut reply).unwrap();
        reply[..len].to_vec()
    });
    (bus, regs)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ventilation_unit_on_a_nodes_rs485_bus_becomes_entities() {
    let broker = enbygg_mqtt_broker::Broker::start(enbygg_mqtt_broker::Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    })
    .await
    .unwrap();
    let port = broker.local_addr().port();
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("enbygg.plc_nodes");
    let hass = Hass::new(CoreConfig::default());
    let cfg = |id: &str| BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        client_id: id.into(),
    };
    let devices = crate::modbus::devices(&[
        json!({
            "node": "StamPLC",
            "name": "Ventilation",
            "profile": "systemair-residential",
            "poll": 1,
        }),
        // No profile and no registers: there to be scanned.
        json!({"node": "StamPLC", "name": "Mystery box", "unit": 2}),
    ])
    .unwrap();
    // Left over from when every unit got the VR/VTR defrosting entity.
    let old = enbygg_core::registry::NewEntry {
        platform: crate::PLATFORM.into(),
        unique_id: "stamplc:ventilation:defrost_state_vr".into(),
        original_name: None,
        original_icon: None,
        device_class: None,
        entity_category: None,
        device_id: None,
    };
    hass.entities()
        .get_or_create("sensor", old, "ventilation_defrosting_vr", |_| false)
        .unwrap();
    crate::start(
        &hass,
        PlcNodesConfig {
            broker: cfg("enbygg"),
            storage: storage.clone(),
            modbus: devices,
            firmware_dir: dir.path().join("firmware"),
            firmware_port: 0,
        },
    )
    .unwrap();
    // The entities exist before the node has said anything, apart from those only some
    // models have.
    assert_eq!(
        state(&hass, "sensor.ventilation_supply_air_temperature").as_deref(),
        Some("unavailable")
    );
    assert!(state(&hass, "sensor.ventilation_defrosting").is_none());
    // Firmware serving is off here (port 0), but network settings are not tied to it.
    assert!(hass.services().has("plc_nodes", "settings"));
    assert!(!hass.services().has("plc_nodes", "update_firmware"));

    let (bus, regs) = vtc700();
    let (fx_tx, mut fx_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move { while fx_rx.recv().await.is_some() {} });
    let node = NodeConfig {
        id: ID.into(),
        name: "StamPLC".into(),
        board: "m5stack-stamplc".into(),
        firmware: "test".into(),
        io: vec![],
        key: Some(node_key(&master_key(&storage).unwrap(), ID).to_vec()),
        bus: Some("PWR-485".into()),
        ..NodeConfig::default()
    };
    let _pins = drive::spawn_with_bus(cfg(ID), node, Stored::default(), vec![], fx_tx, Some(bus));

    until("the supply air temperature", || {
        state(&hass, "sensor.ventilation_supply_air_temperature").filter(|s| s == "18.5")
    })
    .await;
    assert_eq!(
        state(&hass, "sensor.ventilation_outdoor_air_temperature").as_deref(),
        Some("-3.5")
    );
    // The unit said it is a VTC 700: its defrosting entity comes. The VR/VTR one goes once a
    // second reading agrees (below; the unit test of the model shows it set aside till then).
    until("the VTC's defrosting", || {
        state(&hass, "sensor.ventilation_defrosting").filter(|s| s == "Not defrosting")
    })
    .await;
    assert_eq!(
        state(&hass, "select.ventilation_fan_level").as_deref(),
        Some("Normal")
    );
    let a = hass
        .states()
        .get("sensor.ventilation_supply_air_temperature")
        .unwrap();
    assert_eq!(a.attributes.get("unit_of_measurement"), Some(&json!("°C")));

    // Choosing a fan level writes register 101 on the unit, through the node.
    call(
        &hass,
        "select",
        "select_option",
        json!({"entity_id": "select.ventilation_fan_level", "option": "High"}),
    )
    .await
    .unwrap();
    until("the fan level written", || {
        (regs.lock().get(&100) == Some(&3)).then_some(())
    })
    .await;
    until("the fan level read back", || {
        state(&hass, "select.ventilation_fan_level").filter(|s| s == "High")
    })
    .await;
    // A value the unit changes shows up at the next poll.
    regs.lock().insert(213, 201);
    until("the new temperature", || {
        state(&hass, "sensor.ventilation_supply_air_temperature").filter(|s| s == "20.1")
    })
    .await;
    // Those values said VTC 700 again: now the leftover VR/VTR entry goes.
    assert!(
        hass.entities()
            .filter(|e| e.unique_id.ends_with(":defrost_state_vr"))
            .is_empty()
    );

    // A register scan reads the range through the node, skipping what the unit refuses.
    let scan = |first: u16, last: u16| {
        let hass = hass.clone();
        async move {
            call(
                &hass,
                "plc_nodes",
                "modbus_scan",
                json!({"device": "Ventilation", "first": first, "last": last}),
            )
            .await
            .unwrap()
            .unwrap()
        }
    };
    let first = scan(880, 919).await;
    assert_eq!(first["found"], 20, "{first}");
    assert!(first.get("failed").is_none(), "{first}");
    assert!(
        first.get("changed").is_none(),
        "nothing to compare with yet"
    );
    let first = scan(95, 105).await;
    assert_eq!(first["found"], 11);
    assert_eq!(
        first["registers"][5],
        json!({"address": 100, "value": 3, "signed": 3, "hex": "0x0003"})
    );
    // Change the fan level, scan again: the changed register is the fan level's.
    call(
        &hass,
        "select",
        "select_option",
        json!({"entity_id": "select.ventilation_fan_level", "option": "Low"}),
    )
    .await
    .unwrap();
    until("the fan level written", || {
        (regs.lock().get(&100) == Some(&1)).then_some(())
    })
    .await;
    let second = scan(95, 105).await;
    assert_eq!(
        second["changed"],
        json!([{"address": 100, "before": 3, "after": 1}]),
        "{second}"
    );
    // Asking for a device that does not exist says which ones do.
    let err = call(
        &hass,
        "plc_nodes",
        "modbus_scan",
        json!({"device": "Boiler"}),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("there are Ventilation, Mystery box"),
        "{err}"
    );
    // A unit that is not there: the scan gives up after a few silent reads, with advice.
    let silent = call(
        &hass,
        "plc_nodes",
        "modbus_scan",
        json!({"device": "Mystery box", "last": 99}),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(silent["found"], 0);
    assert_eq!(silent["requests"], 3);
    assert!(
        silent["failed"]
            .as_str()
            .unwrap()
            .contains("check the wiring"),
        "{silent}"
    );

    // Finding the devices on the bus: only unit 1 answers, at the bus's speed.
    let find = |data: Json| {
        let hass = hass.clone();
        async move {
            call(&hass, "plc_nodes", "modbus_find", data)
                .await
                .unwrap()
                .unwrap()
        }
    };
    let found = find(json!({"node": "StamPLC", "last": 4})).await;
    assert_eq!(
        found["found"],
        json!([{"unit": 1, "baud": 9600, "parity": "none", "value": 0}]),
        "{found}"
    );
    assert_eq!(found["tries"], 4);
    // Trying speeds too: the unit answers only at the one it listens at.
    let speeds = find(json!({"node": "StamPLC", "last": 2, "speeds": true})).await;
    assert_eq!(speeds["tries"], 20, "{speeds}");
    assert_eq!(
        speeds["found"],
        json!([{"unit": 1, "baud": 9600, "parity": "none", "value": 0}]),
        "{speeds}"
    );
    // Afterwards the port is back at the bus's speed: polling goes on.
    regs.lock().insert(213, 202);
    until("polling after the search", || {
        state(&hass, "sensor.ventilation_supply_air_temperature").filter(|s| s == "20.2")
    })
    .await;
    // Nothing on a range: advice, not an error.
    let none = find(json!({"node": "StamPLC", "first": 10, "last": 12})).await;
    assert_eq!(none["found"], json!([]));
    assert!(
        none["hint"].as_str().unwrap().contains("swap them"),
        "{none}"
    );
}

/// The start of an ESP-IDF app image with this version.
fn app_image(version: &str, len: usize) -> Vec<u8> {
    let mut img: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
    img[0] = 0xE9;
    img[32..36].copy_from_slice(&0xABCD_5432u32.to_le_bytes());
    img[48..80].fill(0);
    img[48..48 + version.len()].copy_from_slice(version.as_bytes());
    img
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn firmware_updates_settings_and_restarts_over_a_real_broker() {
    let broker = enbygg_mqtt_broker::Broker::start(enbygg_mqtt_broker::Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    })
    .await
    .unwrap();
    let port = broker.local_addr().port();
    let firmware_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("enbygg.plc_nodes");
    let fw_dir = dir.path().join("firmware");
    std::fs::create_dir_all(&fw_dir).unwrap();
    let image = app_image("0.3.0", 200_000);
    std::fs::write(fw_dir.join("waveshare-esp32s3-relay-1ch.bin"), &image).unwrap();
    let hass = Hass::new(CoreConfig::default());
    let cfg = |id: &str| BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        client_id: id.into(),
    };
    crate::start(
        &hass,
        PlcNodesConfig {
            broker: cfg("enbygg"),
            storage: storage.clone(),
            modbus: vec![],
            firmware_dir: fw_dir.clone(),
            firmware_port,
        },
    )
    .unwrap();
    let key = node_key(&master_key(&storage).unwrap(), ID);
    let (fx_tx, mut fx_rx) = mpsc::unbounded_channel();
    let node = NodeConfig {
        id: ID.into(),
        name: "Relay-1CH".into(),
        board: "waveshare-esp32s3-relay-1ch".into(),
        firmware: "0.2.0".into(),
        key: Some(key.to_vec()),
        reset_reason: Some("power on".into()),
        slot: Some("ota_0".into()),
        update_room: Some(3 * 1024 * 1024),
        ..NodeConfig::default()
    };
    let _pins = drive::spawn(cfg(ID), node, Stored::default(), vec![], fx_tx);
    let effects = Arc::new(Mutex::new(Vec::<Effect>::new()));
    let fx = effects.clone();
    tokio::spawn(async move {
        while let Some(e) = fx_rx.recv().await {
            fx.lock().push(e);
        }
    });
    until("the node", || {
        state(&hass, "sensor.relay_1ch_plc").filter(|s| s == "no_program")
    })
    .await;
    let attr = |k: &str| {
        hass.states()
            .get("sensor.relay_1ch_plc")
            .and_then(|s| s.attributes.get(k).cloned())
            .unwrap_or(Json::Null)
    };
    until("the reset reason", || {
        (attr("reset_reason") == "power on").then_some(())
    })
    .await;
    assert_eq!(attr("slot"), "ota_0");

    // An update: the image's version, fetched over HTTP, checked against the signed hash.
    let r = call(
        &hass,
        "plc_nodes",
        "update_firmware",
        json!({"node": "Relay-1CH"}),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r["version"], "0.3.0");
    assert_eq!(r["size"], 200_000);
    let fetched = until("the update fetched", || {
        effects.lock().iter().find_map(|e| match e {
            Effect::Updated(b) => Some(b.clone()),
            _ => None,
        })
    })
    .await;
    assert_eq!(fetched, image);
    until("the restart into it", || {
        effects.lock().iter().find_map(|e| match e {
            Effect::Reboot(why) if why.contains("0.3.0") => Some(()),
            _ => None,
        })
    })
    .await;
    until("the update's state", || {
        (attr("update")["state"] == "restarting").then_some(())
    })
    .await;

    // A file that changed after it was offered is refused by its hash: only offered images,
    // whole, are served.
    let mut stale = image.clone();
    stale[1000] ^= 1;
    let sha = enbygg_plc_node::protocol::sha256_hex(&stale);
    let resp = reqwest_free_get(firmware_port, &format!("/firmware/{sha}.bin")).await;
    assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
    let resp = reqwest_free_get(firmware_port, "/firmware/../../enbygg.toml").await;
    assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");

    // Settings: the password reaches the node, hidden on the way.
    call(
        &hass,
        "plc_nodes",
        "settings",
        json!({"node": "Relay-1CH", "wifi_ssid": "joxehome", "wifi_pass": "secret pw", "mqtt_port": 1884}),
    )
    .await
    .unwrap();
    let tried = until("the settings", || {
        effects.lock().iter().find_map(|e| match e {
            Effect::TrySettings(v) => Some(v.clone()),
            _ => None,
        })
    })
    .await;
    assert_eq!(tried["wifi_pass"], "secret pw");
    assert_eq!(tried["mqtt_port"], "1884");
    let e = call(
        &hass,
        "plc_nodes",
        "settings",
        json!({"node": "Relay-1CH", "key": "00"}),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("cannot be changed remotely"), "{e}");

    // And a restart.
    call(
        &hass,
        "plc_nodes",
        "command",
        json!({"node": "Relay-1CH", "cmd": "reboot"}),
    )
    .await
    .unwrap();
    until("the restart", || {
        effects.lock().iter().find_map(|e| {
            matches!(e, Effect::Reboot(why) if why == "asked by enbygg").then_some(())
        })
    })
    .await;
}

/// A plain HTTP GET, the head of the answer as text.
async fn reqwest_free_get(port: u16, path: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    s.write_all(format!("GET {path} HTTP/1.0\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    String::from_utf8_lossy(&out[..out.len().min(200)]).to_string()
}

#[tokio::test]
async fn a_model_the_profile_doesnt_name_removes_nothing_and_a_wrong_one_is_put_right() {
    let hass = Hass::new(CoreConfig::default());
    let devices = crate::modbus::devices(&[json!({
        "node": "StamPLC",
        "name": "Ventilation",
        "profile": "systemair-residential",
    })])
    .unwrap();
    let mut devs = crate::modbus::add_entities(&hass, &std::sync::Weak::new(), devices);
    let hello = json!({"name": "StamPLC"});
    let model = |raw: i64| {
        json!({"devices": {"ventilation": {"online": true, "values": {
            enbygg_plc_node::bus::MODEL_KEY: raw,
        }}}})
    };
    let ids = |hass: &Hass, key: &str| {
        hass.entities()
            .filter(|e| e.unique_id.ends_with(&format!(":{key}")))
            .len()
    };
    let values = |devs: &mut Vec<_>, raw: i64| {
        crate::modbus::apply_values(&hass, devs, "stamplc", &hello, &model(raw))
    };
    // An earlier run left a VR entry. A first reading of 0 (a VR 400, wrong: the unit answers
    // 0 at boot) adds the VR's entities but deletes nothing.
    let leftover = enbygg_core::registry::NewEntry {
        platform: crate::PLATFORM.into(),
        unique_id: "stamplc:ventilation:defrost_state_vr".into(),
        original_name: None,
        original_icon: None,
        device_class: None,
        entity_category: None,
        device_id: None,
    };
    hass.entities()
        .get_or_create("sensor", leftover, "old_vr_defrost", |_| false)
        .unwrap();
    assert!(values(&mut devs, 0));
    assert_eq!(ids(&hass, "rotor_state"), 1);
    // Then 5, a VTC 700, used at once: its defrosting comes and the program is told. The VR's
    // entities are set aside (unavailable), not deleted, until a second reading agrees.
    assert!(values(&mut devs, 5));
    assert_eq!(ids(&hass, "defrost_state"), 1);
    assert_eq!(ids(&hass, "rotor_state"), 1);
    assert!(devs[0].entity_ids.contains_key("defrost_state"));
    assert!(!devs[0].entity_ids.contains_key("rotor_state"));
    let rotor = hass
        .entities()
        .filter(|e| e.unique_id.ends_with(":rotor_state"))[0]
        .entity_id
        .to_string();
    assert_eq!(state(&hass, &rotor).as_deref(), Some("unavailable"));
    // 5 again: sure now, so other models' entries go, the earlier run's too.
    assert!(!values(&mut devs, 5));
    assert_eq!(ids(&hass, "rotor_state"), 0);
    assert_eq!(ids(&hass, "defrost_state_vr"), 0);
    // A value the profile doesn't name (a bad reading, or an unknown firmware): nothing goes.
    assert!(!values(&mut devs, 99));
    assert_eq!(ids(&hass, "defrost_state"), 1);
    // One wrong named reading between right ones changes nothing.
    assert!(!values(&mut devs, 1));
    assert!(!values(&mut devs, 5));
    assert_eq!(ids(&hass, "defrost_state"), 1);
    assert_eq!(ids(&hass, "defrost_state_vr"), 0);
    // Two in a row do: the VR's entity comes, the VTC's goes.
    assert!(!values(&mut devs, 1));
    assert!(values(&mut devs, 1));
    assert_eq!(ids(&hass, "defrost_state"), 0);
    assert_eq!(ids(&hass, "defrost_state_vr"), 1);
    assert!(devs[0].entity_ids.contains_key("defrost_state_vr"));
    assert!(!devs[0].entity_ids.contains_key("defrost_state"));
    // The user renames the VR's entity. Back to a VTC: it stays, unavailable, with its name.
    let vr = hass
        .entities()
        .filter(|e| e.unique_id.ends_with(":defrost_state_vr"))[0]
        .entity_id
        .to_string();
    let patch = enbygg_core::registry::EntityPatch {
        name: Some(Some("VR defrost".into())),
        ..Default::default()
    };
    hass.entities().update(&vr, patch).unwrap();
    values(&mut devs, 5);
    assert!(values(&mut devs, 5));
    assert_eq!(ids(&hass, "defrost_state"), 1);
    assert_eq!(ids(&hass, "defrost_state_vr"), 1);
    assert_eq!(state(&hass, &vr).as_deref(), Some("unavailable"));
    assert_eq!(
        hass.entities().get(&vr).and_then(|e| e.name),
        Some("VR defrost".into())
    );
    // The device page shows the model two readings agreed on.
    let device = hass.devices().list();
    assert_eq!(device[0].model.as_deref(), Some("VTC 700"));
    // The user can delete the kept entity, though its integration still runs.
    assert!(hass.remove_entity(&vr).is_ok());
}

#[tokio::test]
async fn a_unit_that_answered_before_gives_its_models_entities_to_the_program_at_once() {
    let hass = Hass::new(CoreConfig::default());
    let devices = || {
        crate::modbus::devices(&[json!({
            "node": "StamPLC",
            "name": "Ventilation",
            "profile": "systemair-residential",
        })])
        .unwrap()
    };
    let hello = json!({"name": "StamPLC"});
    let vtc = json!({"devices": {"ventilation": {"online": true, "values": {
        enbygg_plc_node::bus::MODEL_KEY: 5,
    }}}});
    let mut devs = crate::modbus::add_entities(&hass, &std::sync::Weak::new(), devices());
    assert!(!devs[0].entity_ids.contains_key("defrost_state"));
    assert!(crate::modbus::apply_values(
        &hass, &mut devs, "stamplc", &hello, &vtc
    ));
    assert!(!crate::modbus::apply_values(
        &hass, &mut devs, "stamplc", &hello, &vtc
    ));
    let first = devs[0].entity_ids.clone();
    // An entry of another model the user changed (kept from a wrong reading once) doesn't go
    // into the next start's message: the device remembers it is a VTC 700.
    let kept = enbygg_core::registry::NewEntry {
        platform: crate::PLATFORM.into(),
        unique_id: "stamplc:ventilation:defrost_state_vr".into(),
        original_name: None,
        original_icon: None,
        device_class: None,
        entity_category: None,
        device_id: None,
    };
    let (kept, _) = hass
        .entities()
        .get_or_create("sensor", kept, "vr_defrost", |_| false)
        .unwrap();
    let patch = enbygg_core::registry::EntityPatch {
        name: Some(Some("VR defrost".into())),
        ..Default::default()
    };
    hass.entities().update(kept.as_str(), patch).unwrap();
    // The next start: the entry an earlier run made is in the node's message from the start,
    // so the message the node keeps doesn't change when the model is read again.
    drop(devs);
    for s in hass.states().all() {
        hass.states()
            .remove(s.entity_id.as_str(), Default::default());
    }
    let mut devs = crate::modbus::add_entities(&hass, &std::sync::Weak::new(), devices());
    assert_eq!(devs[0].entity_ids, first);
    assert!(!crate::modbus::apply_values(
        &hass, &mut devs, "stamplc", &hello, &vtc
    ));
}

#[tokio::test]
async fn a_renamed_register_reaches_the_node_under_its_new_id() {
    let hass = Hass::new(CoreConfig::default());
    let devices = crate::modbus::devices(&[json!({
        "node": "StamPLC",
        "name": "Ventilation",
        "profile": "systemair-residential",
    })])
    .unwrap();
    let hello = json!({"name": "StamPLC"});
    let mut devs = crate::modbus::add_entities(&hass, &std::sync::Weak::new(), devices);
    let (key, old) = devs[0]
        .entity_ids
        .iter()
        .find(|(_, id)| id.starts_with("sensor."))
        .map(|(k, v)| (k.clone(), v.clone()))
        .unwrap();
    let before = crate::modbus::bus_message(&devs.iter().collect::<Vec<_>>());
    hass.rename_entity(&old, "sensor.renamed_register").unwrap();
    assert!(crate::modbus::renamed(
        &mut devs,
        &old,
        "sensor.renamed_register"
    ));
    assert_eq!(devs[0].entity_ids[&key], "sensor.renamed_register");
    let after = crate::modbus::bus_message(&devs.iter().collect::<Vec<_>>());
    assert_ne!(before["hash"], after["hash"]);
    // The node's values land on the renamed entity.
    let values = json!({"devices": {"ventilation": {"online": true, "values": {key.clone(): 7}}}});
    crate::modbus::apply_values(&hass, &mut devs, "stamplc", &hello, &values);
    assert!(hass.states().get("sensor.renamed_register").is_some());
    assert!(hass.states().get(&old).is_none());
    assert!(!crate::modbus::renamed(
        &mut devs,
        "sensor.not_ours",
        "sensor.x"
    ));
}
