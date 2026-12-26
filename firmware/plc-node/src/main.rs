//! enbygg PLC node firmware (docs/plc-nodes.md).
//!
//! All the PLC behaviour is in `enbygg-plc-node`, the same code the simulated node and the
//! tests run. This firmware only connects it to the chip: pins, flash (NVS), Wi-Fi, the clock,
//! MQTT on its own thread, and a serial console for the settings.

#[cfg(not(feature = "stamplc"))]
mod board;
#[cfg(feature = "stamplc")]
#[path = "stamplc/mod.rs"]
mod board;
mod clock;
mod net;
// Only boards with an RS-485 port use it.
#[cfg_attr(not(any(feature = "stamplc", feature = "relay1ch")), allow(dead_code))]
mod rs485;
mod screen;
mod settings;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use enbygg_plc_node::{Clock, Input, Node, NodeConfig, Output, Stored};
use enbygg_rules::WallClock;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use esp_idf_svc::sntp::EspSntp;
use esp_idf_svc::wifi::{AuthMethod, ClientConfiguration, Configuration, EspWifi};
use serde_json::Value as Json;

use screen::{BoardOptions, Screen};
use settings::Settings;

const FIRMWARE: &str = env!("CARGO_PKG_VERSION");
/// How often analog inputs are read.
const ANALOG_EVERY: Duration = Duration::from_millis(100);
/// How often a lost Wi-Fi connection is tried again.
const WIFI_RETRY: Duration = Duration::from_secs(10);

fn main() {
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();
    if let Err(e) = run() {
        log::error!("{e}; restarting in 10 s");
        std::thread::sleep(Duration::from_secs(10));
        esp_idf_svc::hal::reset::restart();
    }
}

fn run() -> Result<(), String> {
    let e = |e: esp_idf_svc::sys::EspError| e.to_string();
    if !clock::self_check() {
        log::error!("the calendar check failed: times of day will be wrong");
    }
    let peripherals = Peripherals::take().map_err(e)?;
    let sysloop = EspSystemEventLoop::take().map_err(e)?;
    let partition = EspDefaultNvsPartition::take().map_err(e)?;
    let mut nvs = EspNvs::new(partition.clone(), "enbygg", true).map_err(e)?;

    // The pins first, at their safe values, before anything that can take time.
    let on = |key| settings::get(&nvs, key).is_some_and(|v| v == "1" || v == "true");
    let options = BoardOptions {
        invert_inputs: on("invert_inputs"),
        flip_display: on("flip_display"),
    };
    let mut board = board::Board::new(
        peripherals.pins,
        peripherals.adc1,
        peripherals.i2c0,
        peripherals.spi2,
        peripherals.uart1,
        options,
    )?;

    let mut wifi = EspWifi::new(peripherals.modem, sysloop, Some(partition)).map_err(e)?;
    let mac = wifi.sta_netif().get_mac().map_err(e)?;
    let id: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    let mut settings = Settings::load(&nvs, &id);
    log::info!(
        "enbygg PLC node {FIRMWARE}, id {id}, \"{}\" on {}",
        settings.name,
        board::BOARD
    );
    if settings.key.is_none() {
        log::warn!(
            "no key set: this node accepts unsigned programs. Set one: `set key <enbygg plc-key {id}>`"
        );
    }

    let stored = Stored {
        program: load_json(&nvs, "program"),
        retained: load_json(&nvs, "retained"),
        counter: load_json(&nvs, "counter")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        out_base: load_json(&nvs, "out_base")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        bus: load_json(&nvs, "bus"),
    };
    let config = NodeConfig {
        id: id.clone(),
        name: settings.name.clone(),
        board: board::BOARD.into(),
        firmware: FIRMWARE.into(),
        io: board.io(),
        key: settings.key.clone(),
        bus: board.rs485.as_ref().map(|p| p.description.to_string()),
    };
    let start = Instant::now();
    let mut wall = WallClock { tod: 0, weekday: 1 };
    let now = |wall: &mut WallClock, s: &Settings| {
        if let Some(w) = clock::wall(s.utc_offset_min, s.eu_dst) {
            *wall = w;
        }
        Clock {
            mono_us: start.elapsed().as_micros() as i64,
            wall: WallClock {
                tod: wall.tod,
                weekday: wall.weekday,
            },
        }
    };
    let first = board.snapshot();
    let first: Vec<(&str, f64)> = first.iter().map(|(a, v)| (a.as_str(), *v)).collect();
    let (mut node, out) = Node::new(config, stored, &first, now(&mut wall, &settings));

    // Network: Wi-Fi from this loop (its calls return at once), MQTT on its own thread.
    let online = Arc::new(AtomicBool::new(false));
    let (up_tx, up_rx) = channel();
    let mut down: Option<Sender<net::Down>> = None;
    if !settings.wifi_ssid.is_empty() && !settings.mqtt_host.is_empty() {
        let auth = if settings.wifi_pass.is_empty() {
            AuthMethod::None
        } else {
            AuthMethod::WPA2Personal
        };
        wifi.set_configuration(&Configuration::Client(ClientConfiguration {
            ssid: settings
                .wifi_ssid
                .as_str()
                .try_into()
                .map_err(|_| "the Wi-Fi name is too long")?,
            password: settings
                .wifi_pass
                .as_str()
                .try_into()
                .map_err(|_| "the Wi-Fi password is too long")?,
            auth_method: auth,
            ..Default::default()
        }))
        .map_err(e)?;
        wifi.start().map_err(e)?;
        if let Err(err) = wifi.connect() {
            log::warn!("Wi-Fi: {err}");
        }
        let target = net::Target {
            host: settings.mqtt_host.clone(),
            port: settings.mqtt_port,
            username: settings.mqtt_user.clone(),
            password: settings.mqtt_pass.clone(),
            client_id: format!("enbygg-plc-{id}"),
            will: node.last_will(),
        };
        down = Some(net::spawn(target, online.clone(), up_tx).map_err(|e| e.to_string())?);
    } else {
        log::warn!(
            "no Wi-Fi or broker set: running offline. Set them with `set wifi_ssid …`, `set mqtt_host …`"
        );
    }
    let _sntp = EspSntp::new_default().map_err(e)?;

    let console = console();
    let mut io = Io {
        board: &mut board,
        nvs: &mut nvs,
        down: down.as_ref(),
        screen: Screen {
            name: settings.name.clone(),
            ..Screen::default()
        },
    };
    io.apply(out);
    let mut last_analog = Instant::now();
    let mut last_wifi = Instant::now();
    loop {
        // Wi-Fi: up or down, tried again now and then.
        let up = wifi.is_connected().unwrap_or(false) && wifi.sta_netif().is_up().unwrap_or(false);
        if up != online.load(Ordering::Relaxed) {
            if up {
                if let Ok(ip) = wifi.sta_netif().get_ip_info() {
                    log::info!("Wi-Fi: connected, {}", ip.ip);
                    io.screen.ip = Some(ip.ip.to_string());
                }
            } else {
                log::warn!("Wi-Fi: lost");
                io.screen.ip = None;
                io.screen.broker = false;
            }
            online.store(up, Ordering::Relaxed);
        }
        if !up && down.is_some() && last_wifi.elapsed() > WIFI_RETRY {
            last_wifi = Instant::now();
            let _ = wifi.connect();
        }

        // From the network.
        loop {
            let input = match up_rx.try_recv() {
                Ok(net::Up::Connected) => {
                    io.screen.broker = true;
                    Input::Connected
                }
                Ok(net::Up::Message { topic, payload }) => Input::Message { topic, payload },
                Ok(net::Up::Lost) => {
                    io.screen.broker = false;
                    continue;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };
            io.apply(node.handle(input, now(&mut wall, &settings)));
        }

        // The pins.
        let analog = last_analog.elapsed() >= ANALOG_EVERY;
        if analog {
            last_analog = Instant::now();
        }
        for (addr, value) in io.board.poll(analog) {
            io.apply(node.handle(Input::Pin { addr, value }, now(&mut wall, &settings)));
        }

        // The RS-485 bus's answers.
        if let Some(frame) = io.board.rs485.as_ref().and_then(rs485::Port::reply) {
            io.apply(node.handle(Input::BusReply { frame }, now(&mut wall, &settings)));
        }

        // Scans and the node's own timers.
        let c = now(&mut wall, &settings);
        if c.mono_us >= node.next_deadline() {
            io.apply(node.handle(Input::Tick, c));
        }

        // The screen, if the board has one.
        io.board.show(&io.screen);

        // The console.
        if let Ok(line) = console.try_recv() {
            command(&line, io.nvs, &mut settings, &id);
        }

        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Carries out what the node asks for.
struct Io<'a> {
    board: &'a mut board::Board,
    nvs: &'a mut EspNvs<NvsDefault>,
    down: Option<&'a Sender<net::Down>>,
    screen: Screen,
}

impl Io<'_> {
    fn apply(&mut self, out: Vec<Output>) {
        for o in out {
            match o {
                Output::SetPin { addr, value } => self.board.set(&addr, value),
                Output::Save { key, data } => {
                    let bytes = if data.is_null() {
                        Vec::new()
                    } else {
                        data.to_string().into_bytes()
                    };
                    let r = if bytes.is_empty() {
                        self.nvs.remove(key).map(|_| ())
                    } else {
                        self.nvs.set_blob(key, &bytes)
                    };
                    if let Err(e) = r {
                        log::error!("cannot save {key}: {e}");
                    }
                }
                Output::Log { warn, text } => {
                    if warn {
                        log::warn!("{text}");
                    } else {
                        log::info!("{text}");
                    }
                }
                Output::Publish {
                    topic,
                    payload,
                    retain,
                } => {
                    if topic.ends_with("/status") {
                        self.screen.status(&payload);
                    }
                    self.send(net::Down::Publish {
                        topic,
                        payload,
                        retain,
                    })
                }
                Output::Subscribe(t) => self.send(net::Down::Subscribe(t)),
                Output::Unsubscribe(t) => self.send(net::Down::Unsubscribe(t)),
                Output::BusOpen {
                    baud,
                    parity,
                    stop_bits,
                } => {
                    if let Some(p) = &self.board.rs485 {
                        p.open(baud, parity, stop_bits);
                    }
                }
                Output::BusSend {
                    frame,
                    reply_len,
                    timeout_ms,
                } => {
                    if let Some(p) = &self.board.rs485 {
                        p.send(frame, reply_len, timeout_ms);
                    }
                }
            }
        }
    }

    fn send(&self, d: net::Down) {
        if let Some(tx) = self.down {
            let _ = tx.send(d);
        }
    }
}

fn load_json(nvs: &EspNvs<NvsDefault>, key: &str) -> Option<Json> {
    let len = nvs.blob_len(key).ok().flatten()?;
    let mut buf = vec![0u8; len];
    let bytes = nvs.get_blob(key, &mut buf).ok().flatten()?;
    serde_json::from_slice(bytes).ok()
}

/// Lines typed on the serial console.
fn console() -> Receiver<String> {
    let (tx, rx) = channel();
    let spawned = std::thread::Builder::new()
        .name("console".into())
        .stack_size(6 * 1024)
        .spawn(move || {
            use std::io::Read;
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            let mut stdin = std::io::stdin();
            loop {
                match stdin.read(&mut byte) {
                    Ok(1) => match byte[0] {
                        b'\n' | b'\r' => {
                            if !line.is_empty() {
                                let text = String::from_utf8_lossy(&line).trim().to_string();
                                line.clear();
                                if tx.send(text).is_err() {
                                    return;
                                }
                            }
                        }
                        b => {
                            if line.len() < 200 {
                                line.push(b);
                            }
                        }
                    },
                    _ => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        });
    if let Err(e) = spawned {
        log::warn!("no console: {e}");
    }
    rx
}

fn command(line: &str, nvs: &mut EspNvs<NvsDefault>, settings: &mut Settings, id: &str) {
    let mut parts = line.splitn(3, ' ');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("set"), Some(key), value) => {
            match settings::set(nvs, key, value.unwrap_or("").trim()) {
                Ok(()) => println!("ok: {key} saved; `reboot` to use it"),
                Err(err) => println!("error: {err}"),
            }
        }
        (Some("show"), None, None) => {
            println!("id {id}");
            for (key, _, secret) in settings::KEYS {
                let v = settings::get(nvs, key);
                let shown = match (&v, secret) {
                    (None, _) => "(not set)".to_string(),
                    (Some(_), true) => "(set)".to_string(),
                    (Some(v), false) => v.clone(),
                };
                println!("{key} {shown}");
            }
        }
        (Some("erase"), Some("program"), None) => {
            let _ = nvs.remove("program");
            let _ = nvs.remove("retained");
            println!("ok: program erased; `reboot` to start without it");
        }
        (Some("reboot"), None, None) => esp_idf_svc::hal::reset::restart(),
        _ => println!("commands: show, set <setting> <value>, erase program, reboot"),
    }
    *settings = Settings::load(nvs, id);
}
