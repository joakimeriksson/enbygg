//! A simulated Systemair VTC 700 behind a Modbus TCP gateway, for trying the Modbus plugin
//! without hardware.
//!
//! ```sh
//! cargo run -p enbygg-plugin-modbus --example sim_systemair -- --port 5020
//! ```
//! Then in `enbygg.toml`:
//! ```toml
//! [[plugin]]
//! use = "modbus"
//! host = "127.0.0.1"
//! port = 5020
//! profile = "systemair-residential"
//! ```
//!
//! Registers follow the D24810 manual (numbered from 1, so register N is protocol address
//! N − 1); unlisted registers read 0, as on the real unit. Temperatures drift, fan speeds follow
//! the fan level, and the filter alarm comes on after 90 days. Writes are printed; writes to
//! registers the manual doesn't list as writable are ignored, as the unit does. Unit addresses
//! other than `--unit` get the gateway's "no answer from that unit" exception.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use enbygg_modbus::pdu::{self, ServerRequest};
use enbygg_modbus::{Exception, Table, tcp};

/// Registers (manual numbering) a master may write, per the manual's R/W column.
const WRITABLE: &[u16] = &[101, 103, 105, 107, 207, 549, 601, 602];

struct Unit {
    regs: BTreeMap<u16, i32>,
    started: Instant,
}

impl Unit {
    fn new() -> Self {
        let mut regs = BTreeMap::new();
        for (r, v) in [
            (501, 5),
            (502, 1),
            (503, 22),
            (504, 3),
            (101, 2),
            (108, 1),
            (207, 3),
            (601, 6),
            (602, 87),
            (651, 0),
        ] {
            regs.insert(r, v);
        }
        Unit {
            regs,
            started: Instant::now(),
        }
    }

    /// Live values, computed when read.
    fn value(&self, register: u16) -> u16 {
        let t = self.started.elapsed().as_secs_f64();
        let wave = |period: f64, amp: f64| amp * (t * std::f64::consts::TAU / period).sin();
        let level = self.regs.get(&101).copied().unwrap_or(2);
        let rpm = match level {
            0 => 0,
            1 => 1250,
            3 => 2650,
            _ => 1890,
        };
        let outdoor = -5.3 + wave(600.0, 1.5);
        let v: i32 = match register {
            109 | 110 => [0, 35, 55, 80, 55][level.clamp(0, 4) as usize],
            111 => rpm + (wave(37.0, 12.0) as i32),
            112 => (rpm as f64 * 0.97) as i32,
            214 => ((18.2 + wave(300.0, 0.4)) * 10.0).round() as i32,
            215 => ((21.9 + wave(900.0, 0.2)) * 10.0).round() as i32,
            216 => ((outdoor + 9.0) * 10.0).round() as i32,
            217 => ((19.0 + wave(300.0, 0.3)) * 10.0).round() as i32,
            218 => (outdoor * 10.0).round() as i32,
            301 => 0,
            751 => {
                if outdoor < -5.0 {
                    0b10
                } else {
                    0
                }
            }
            801 => i32::from(self.regs.get(&602).copied().unwrap_or(0) >= 90),
            802 => i32::from(self.value(801) != 0),
            r => self.regs.get(&r).copied().unwrap_or(0),
        };
        v as u16
    }

    fn write(&mut self, register: u16, value: u16) {
        if !WRITABLE.contains(&register) {
            println!("write to register {register} = {value} ignored (not writable)");
            return;
        }
        if register == 549 {
            if value == 165 {
                println!("register 549 = 165: settings stored in EEPROM");
            }
            return;
        }
        println!("register {register} = {value}");
        self.regs.insert(register, i32::from(value));
    }
}

fn serve(mut s: TcpStream, unit: Arc<Mutex<Unit>>, address: u8) {
    let peer = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
    println!("{peer} connected");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        while let Some(Ok(len)) = tcp::frame_len(&buf) {
            if buf.len() < len {
                break;
            }
            let frame: Vec<u8> = buf.drain(..len).collect();
            let Ok(f) = tcp::parse(&frame) else { continue };
            let func = pdu::request_function(f.pdu);
            let mut out = [0u8; pdu::MAX_PDU];
            let n = if f.unit != address {
                pdu::encode_exception(func, Exception::GATEWAY_TARGET_FAILED, &mut out)
            } else {
                let mut u = unit.lock().unwrap_or_else(|e| e.into_inner());
                match pdu::parse_request(f.pdu) {
                    Ok(ServerRequest::Read {
                        table: Table::Holding | Table::Input,
                        address,
                        count,
                    }) => pdu::encode_registers(
                        func,
                        (address..address + count).map(|a| u.value(a.saturating_add(1))),
                        &mut out,
                    ),
                    Ok(ServerRequest::Read { address, count, .. }) => {
                        // Coil k is bit (k + 15) % 16 of register (k + 15) / 16.
                        let bits: Vec<bool> = (address..address + count)
                            .map(|c| {
                                let c = u32::from(c) + 1;
                                let reg = c.div_ceil(16) as u16;
                                u.value(reg) >> ((c + 15) % 16) & 1 == 1
                            })
                            .collect();
                        pdu::encode_bits(func, bits, &mut out)
                    }
                    Ok(ServerRequest::WriteRegister { address, value }) => {
                        u.write(address + 1, value);
                        pdu::encode_write_ack(func, address, value, &mut out)
                    }
                    Ok(ServerRequest::WriteRegisters { address, values }) => {
                        for (i, v) in values.iter().enumerate() {
                            u.write(address + 1 + i as u16, v);
                        }
                        pdu::encode_write_ack(func, address, values.len() as u16, &mut out)
                    }
                    Ok(_) => pdu::encode_exception(func, Exception::ILLEGAL_FUNCTION, &mut out),
                    Err(e) => pdu::encode_exception(func, e, &mut out),
                }
            };
            let Ok(n) = n else { continue };
            // An RS-485 round trip at 19200 baud takes a few milliseconds.
            std::thread::sleep(Duration::from_millis(15));
            let mut reply = [0u8; tcp::MAX_FRAME];
            if let Ok(m) = tcp::encode(f.transaction, f.unit, &out[..n], &mut reply)
                && s.write_all(&reply[..m]).is_err()
            {
                break;
            }
        }
        if let Some(Err(_)) = tcp::frame_len(&buf) {
            println!("{peer}: not Modbus TCP, closing");
            break;
        }
    }
    println!("{peer} disconnected");
}

fn main() -> std::io::Result<()> {
    let mut port = 5020u16;
    let mut address = 1u8;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => port = args.next().and_then(|v| v.parse().ok()).unwrap_or(port),
            "--unit" => address = args.next().and_then(|v| v.parse().ok()).unwrap_or(address),
            other => eprintln!("ignoring {other}; options are --port N and --unit N"),
        }
    }
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    println!("simulated Systemair VTC 700 on 127.0.0.1:{port}, unit {address}");
    let unit = Arc::new(Mutex::new(Unit::new()));
    for s in listener.incoming().flatten() {
        let unit = unit.clone();
        std::thread::spawn(move || serve(s, unit, address));
    }
    Ok(())
}
