//! The RS-485 port, on its own thread: the main loop hands it frames and picks up the answers,
//! so PLC scans never wait for the serial line.
//!
//! The UART runs in ESP-IDF's RS-485 half-duplex mode, which drives the transceiver's
//! driver-enable pin (on the RTS pin) itself while a frame goes out.

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use enbygg_plc_node::bus::Parity;
use esp_idf_svc::hal::delay::TickType;
use esp_idf_svc::hal::gpio::{InputPin, OutputPin};
use esp_idf_svc::hal::uart::{Uart, UartDriver, config};
use esp_idf_svc::hal::units::Hertz;

enum Cmd {
    Open {
        baud: u32,
        parity: Parity,
        stop_bits: u8,
    },
    Send {
        frame: Vec<u8>,
        reply_len: usize,
        timeout_ms: u32,
    },
}

/// The main loop's end of the port.
pub struct Port {
    cmds: Sender<Cmd>,
    replies: Receiver<Vec<u8>>,
    /// For people, in the node's hello: which connector and pins.
    pub description: &'static str,
}

impl Port {
    pub fn open(&self, baud: u32, parity: Parity, stop_bits: u8) {
        let _ = self.cmds.send(Cmd::Open {
            baud,
            parity,
            stop_bits,
        });
    }

    pub fn send(&self, frame: Vec<u8>, reply_len: usize, timeout_ms: u32) {
        let _ = self.cmds.send(Cmd::Send {
            frame,
            reply_len,
            timeout_ms,
        });
    }

    /// The answer to the last frame sent, once it is in (empty if none came).
    pub fn reply(&self) -> Option<Vec<u8>> {
        match self.replies.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }
}

/// Start the port's thread on `uart`, with `de` as the transceiver's driver enable.
pub fn spawn(
    uart: impl Uart + 'static,
    tx: impl OutputPin + 'static,
    rx: impl InputPin + 'static,
    de: impl OutputPin + 'static,
    description: &'static str,
) -> Result<Port, String> {
    let cfg = config::Config::new()
        .baudrate(Hertz(9_600))
        .mode(config::Mode::RS485HalfDuplex);
    let driver = UartDriver::new(
        uart,
        tx,
        rx,
        Option::<esp_idf_svc::hal::gpio::AnyInputPin>::None,
        Some(de),
        &cfg,
    )
    .map_err(|e| format!("RS-485: {e}"))?;
    let (cmd_tx, cmd_rx) = channel::<Cmd>();
    let (reply_tx, reply_rx) = channel();
    std::thread::Builder::new()
        .name("rs485".into())
        .stack_size(4096)
        .spawn(move || {
            let mut gap = gap_for(9_600);
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    Cmd::Open {
                        baud,
                        parity,
                        stop_bits,
                    } => {
                        let parity = match parity {
                            Parity::None => config::Parity::ParityNone,
                            Parity::Even => config::Parity::ParityEven,
                            Parity::Odd => config::Parity::ParityOdd,
                        };
                        let stop = if stop_bits == 2 {
                            config::StopBits::STOP2
                        } else {
                            config::StopBits::STOP1
                        };
                        let r = driver
                            .change_baudrate(Hertz(baud))
                            .and_then(|d| d.change_parity(parity))
                            .and_then(|d| d.change_stop_bits(stop));
                        match r {
                            Ok(_) => log::info!(
                                "RS-485: {baud} baud, {parity:?}, {stop_bits} stop bit(s)"
                            ),
                            Err(e) => log::error!("RS-485: cannot set {baud} baud: {e}"),
                        }
                        gap = gap_for(baud);
                    }
                    Cmd::Send {
                        frame,
                        reply_len,
                        timeout_ms,
                    } => {
                        // The line must be quiet for 3.5 characters between frames.
                        std::thread::sleep(gap);
                        let _ = driver.clear_rx();
                        let reply = exchange(&driver, &frame, reply_len, timeout_ms);
                        if reply_tx.send(reply).is_err() {
                            return;
                        }
                    }
                }
            }
        })
        .map_err(|e| format!("RS-485 thread: {e}"))?;
    Ok(Port {
        cmds: cmd_tx,
        replies: reply_rx,
        description,
    })
}

/// 3.5 characters of 11 bits, at least 1.75 ms, as the Modbus serial-line spec says.
fn gap_for(baud: u32) -> Duration {
    let us = if baud > 19_200 {
        1_750
    } else {
        38_500_000 / baud.max(1)
    };
    Duration::from_micros(u64::from(us) + 500)
}

/// Send a frame, then read until the reply is whole, an exception has come, or the time is up.
fn exchange(driver: &UartDriver<'_>, frame: &[u8], reply_len: usize, timeout_ms: u32) -> Vec<u8> {
    let mut sent = 0;
    while sent < frame.len() {
        match driver.write(&frame[sent..]) {
            Ok(n) => sent += n,
            Err(e) => {
                log::warn!("RS-485: write: {e}");
                return Vec::new();
            }
        }
    }
    let _ = driver.wait_tx_done(TickType::from(Duration::from_millis(100)).0);
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    let mut buf = Vec::with_capacity(reply_len);
    let mut chunk = [0u8; 64];
    loop {
        let whole =
            buf.len() >= reply_len || (buf.len() >= 5 && buf.get(1).is_some_and(|f| f & 0x80 != 0));
        if whole || Instant::now() >= deadline {
            break;
        }
        match driver.read(&mut chunk, TickType::from(Duration::from_millis(5)).0) {
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => {}
        }
    }
    // A transceiver that hears itself would hand back our own frame first.
    if buf.starts_with(frame) {
        buf.drain(..frame.len());
    }
    buf
}
