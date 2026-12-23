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
    let devices = crate::modbus::devices(&[json!({
        "node": "StamPLC",
        "name": "Ventilation",
        "profile": "systemair-residential",
        "poll": 1,
    })])
    .unwrap();
    crate::start(
        &hass,
        PlcNodesConfig {
            broker: cfg("enbygg"),
            storage: storage.clone(),
            modbus: devices,
        },
    )
    .unwrap();
    // The entities exist before the node has said anything.
    assert_eq!(
        state(&hass, "sensor.ventilation_supply_air_temperature").as_deref(),
        Some("unavailable")
    );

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
}
