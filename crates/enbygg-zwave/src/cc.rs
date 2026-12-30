//! Command classes: the messages between the controller and a device. Each starts with the
//! command class and the command; the rest depends on them.

/// Command class IDs.
pub mod id {
    pub const BASIC: u8 = 0x20;
    pub const SWITCH_BINARY: u8 = 0x25;
    pub const SWITCH_MULTILEVEL: u8 = 0x26;
    pub const SENSOR_BINARY: u8 = 0x30;
    pub const SENSOR_MULTILEVEL: u8 = 0x31;
    pub const METER: u8 = 0x32;
    pub const CRC_16: u8 = 0x56;
    pub const MULTI_CHANNEL: u8 = 0x60;
    pub const SUPERVISION: u8 = 0x6C;
    pub const NOTIFICATION: u8 = 0x71;
    pub const MANUFACTURER_SPECIFIC: u8 = 0x72;
    pub const BATTERY: u8 = 0x80;
    pub const WAKE_UP: u8 = 0x84;
    pub const ASSOCIATION: u8 = 0x85;
    pub const MULTI_CHANNEL_ASSOCIATION: u8 = 0x8E;
    pub const MULTI_COMMAND: u8 = 0x8F;
    pub const SECURITY: u8 = 0x98;
    pub const SECURITY_2: u8 = 0x9F;
}

/// A report (or a command a device sends to its lifeline, such as Basic Set from a sensor),
/// decoded.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// Basic Report or Basic Set: 0 off, 1–99 a level, 0xFF on.
    Basic {
        value: u8,
    },
    /// `None`: the device does not know (0xFE).
    SwitchBinary {
        on: Option<bool>,
    },
    /// 0–99; `None`: unknown (0xFE), or 0xFF "on at the last level" from a v1 device.
    SwitchMultilevel {
        level: Option<u8>,
    },
    /// `kind`: the sensor type of version 2 (10 door/window, 12 motion, …), when given.
    SensorBinary {
        on: bool,
        kind: Option<u8>,
    },
    SensorMultilevel {
        kind: u8,
        scale: u8,
        value: f64,
    },
    SensorMultilevelSupported {
        kinds: Vec<u8>,
    },
    /// `kind`: 1 electric, 2 gas, 3 water, 4 heating, 5 cooling. `scale` 0–7, and 8 + scale 2
    /// for version 4's extra scales (8 kVar, 9 kVarh).
    Meter {
        kind: u8,
        scale: u8,
        value: f64,
    },
    MeterSupported {
        kind: u8,
        scales: Vec<u8>,
    },
    /// 0–100 %; `low`: the device says its battery is low (0xFF).
    Battery {
        level: Option<u8>,
        low: bool,
    },
    /// Notification (alarm) version 2+: `kind` 5 water, 6 access control, 7 home security, …;
    /// `event` 0 idle, with the event that ended in `param`.
    Notification {
        kind: u8,
        event: u8,
        param: Option<u8>,
    },
    /// A sleeping device woke up: send what is waiting, then No More Information.
    WakeUp,
    /// How often it wakes up, and which node it tells.
    WakeUpInterval {
        seconds: u32,
        node: u8,
    },
    ManufacturerSpecific {
        manufacturer: u16,
        product_type: u16,
        product: u16,
    },
    /// Multi Channel: how many endpoints (individual and aggregated) the device has.
    EndPoints {
        count: u8,
    },
    /// Multi Channel: one endpoint's device class and command classes.
    Capability {
        endpoint: u8,
        generic: u8,
        specific: u8,
        ccs: Vec<u8>,
    },
    /// Anything enbygg does not read (yet).
    Other {
        cc: u8,
        cmd: u8,
    },
}

/// A command from a device, out of its encapsulations.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// 0 for the device itself (the root), else the Multi Channel endpoint it came from.
    pub endpoint: u8,
    pub cmd: Vec<u8>,
    /// The device asked for a Supervision Report with this session ID.
    pub supervision: Option<u8>,
}

/// Take a command out of Multi Command, Multi Channel, Supervision and CRC-16 encapsulation, in
/// any nesting. Multi Command holds several, so this returns a list. Security-encapsulated
/// commands come back as they are (enbygg cannot decrypt them yet).
pub fn unwrap(cmd: &[u8]) -> Vec<Message> {
    let mut out = Vec::new();
    open(cmd, 0, None, 0, &mut out);
    out
}

fn open(cmd: &[u8], endpoint: u8, supervision: Option<u8>, depth: u8, out: &mut Vec<Message>) {
    // Each layer adds bytes, so real nesting is shallow; this bounds a hostile frame.
    if depth > 4 {
        return;
    }
    match cmd {
        // Multi Channel Command Encapsulation: source endpoint, destination, command.
        [id::MULTI_CHANNEL, 0x0D, source, _destination, inner @ ..] if !inner.is_empty() => {
            open(inner, source & 0x7F, supervision, depth + 1, out);
        }
        // Supervision Get: properties (session ID in the low 6 bits), length, command.
        [id::SUPERVISION, 0x01, props, len, rest @ ..] => {
            let inner = &rest[..usize::from(*len).min(rest.len())];
            open(inner, endpoint, Some(props & 0x3F), depth + 1, out);
        }
        // CRC-16 Encapsulation: command, then a CRC over everything before it.
        [id::CRC_16, 0x01, ..] if cmd.len() >= 5 => {
            let (body, crc) = cmd.split_at(cmd.len() - 2);
            if crc16(body) == u16::from_be_bytes([crc[0], crc[1]]) {
                open(&body[2..], endpoint, supervision, depth + 1, out);
            }
        }
        // Multi Command: a count, then each command with its length.
        [id::MULTI_COMMAND, 0x01, count, rest @ ..] => {
            let mut rest = rest;
            for _ in 0..*count {
                let Some((&len, tail)) = rest.split_first() else {
                    break;
                };
                let len = usize::from(len).min(tail.len());
                open(&tail[..len], endpoint, supervision, depth + 1, out);
                rest = &tail[len..];
            }
        }
        [] => {}
        _ => out.push(Message {
            endpoint,
            cmd: cmd.to_vec(),
            supervision,
        }),
    }
}

/// CRC-16-CCITT (polynomial 0x1021, initial value 0x1D0F), as CRC-16 Encapsulation uses.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0x1D0F;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Decode a command (already unwrapped).
pub fn parse(cmd: &[u8]) -> Option<Report> {
    let (&cc, rest) = cmd.split_first()?;
    let (&command, data) = rest.split_first()?;
    let byte = |i: usize| data.get(i).copied();
    let report = match (cc, command) {
        (id::BASIC, 0x01 | 0x03) => Report::Basic { value: byte(0)? },
        (id::SWITCH_BINARY, 0x03) => Report::SwitchBinary {
            on: match byte(0)? {
                0x00 => Some(false),
                0xFE => None,
                _ => Some(true),
            },
        },
        (id::SWITCH_MULTILEVEL, 0x03) => Report::SwitchMultilevel {
            level: match byte(0)? {
                l @ 0..=99 => Some(l),
                _ => None,
            },
        },
        (id::SENSOR_BINARY, 0x03) => Report::SensorBinary {
            on: byte(0)? != 0,
            kind: byte(1).filter(|k| *k != 0 && *k != 0xFF),
        },
        (id::SENSOR_MULTILEVEL, 0x05) => {
            let (scale, value) = number(data.get(1..)?)?;
            Report::SensorMultilevel {
                kind: byte(0)?,
                scale,
                value,
            }
        }
        (id::SENSOR_MULTILEVEL, 0x02) => Report::SensorMultilevelSupported {
            kinds: crate::api::nodes_in(data),
        },
        (id::METER, 0x02) => {
            let first = byte(0)?;
            let (low, value) = number(data.get(1..)?)?;
            let size = usize::from(byte(1)? & 0x07);
            let mut scale = (first >> 5 & 0x04) | low;
            // Version 4: scale 7 means "look in Scale 2", the byte after the value, the delta
            // time and the previous value (when the delta time is not 0).
            if scale == 7 {
                let delta = u16::from_be_bytes([byte(2 + size)?, byte(3 + size)?]);
                let at = if delta == 0 { 4 + size } else { 4 + 2 * size };
                // From the device: a Scale 2 past the last scale is no scale.
                scale = 8u8.checked_add(byte(at)?)?;
            }
            Report::Meter {
                kind: first & 0x1F,
                scale,
                value,
            }
        }
        (id::METER, 0x04) => {
            let kind = byte(0)? & 0x1F;
            let mask = byte(1)?;
            // Version 4: bit 7 means more scales follow, in Scale 2; in version 3 it is scale 7.
            let more = mask & 0x80 != 0 && data.len() > 2;
            let top = if more { 7 } else { 8 };
            let mut scales: Vec<u8> = (0..top).filter(|b| mask >> b & 1 == 1).collect();
            if more {
                let n = usize::from(byte(2).unwrap_or(0));
                for (i, m) in data.iter().skip(3).take(n).enumerate() {
                    for b in 0..8 {
                        if m >> b & 1 == 1
                            && let Ok(s) = u8::try_from(8 + i * 8 + b)
                        {
                            scales.push(s);
                        }
                    }
                }
            }
            Report::MeterSupported { kind, scales }
        }
        (id::BATTERY, 0x03) => match byte(0)? {
            0xFF => Report::Battery {
                level: Some(0),
                low: true,
            },
            l => Report::Battery {
                level: Some(l.min(100)),
                low: false,
            },
        },
        (id::NOTIFICATION, 0x05) => {
            // Version 2+: V1 alarm type, V1 level, reserved, status, type, event, then a byte
            // whose low 5 bits are the length of the event parameters.
            let kind = byte(4)?;
            let event = byte(5)?;
            let params = usize::from(byte(6).unwrap_or(0) & 0x1F);
            let param = if params > 0 { byte(7) } else { None };
            Report::Notification { kind, event, param }
        }
        (id::WAKE_UP, 0x07) => Report::WakeUp,
        (id::WAKE_UP, 0x06) => match data {
            [a, b, c, node, ..] => Report::WakeUpInterval {
                seconds: u32::from_be_bytes([0, *a, *b, *c]),
                node: *node,
            },
            _ => return None,
        },
        (id::MANUFACTURER_SPECIFIC, 0x05) => {
            let word = |i: usize| Some(u16::from_be_bytes([byte(i)?, byte(i + 1)?]));
            Report::ManufacturerSpecific {
                manufacturer: word(0)?,
                product_type: word(2)?,
                product: word(4)?,
            }
        }
        (id::MULTI_CHANNEL, 0x08) => {
            // Version 4 adds aggregated endpoints in the third byte; they follow the individual
            // ones in numbering.
            let individual = byte(1)? & 0x7F;
            let aggregated = byte(2).unwrap_or(0) & 0x7F;
            Report::EndPoints {
                count: individual.saturating_add(aggregated),
            }
        }
        (id::MULTI_CHANNEL, 0x0A) => Report::Capability {
            endpoint: byte(0)? & 0x7F,
            generic: byte(1)?,
            specific: byte(2)?,
            ccs: data
                .get(3..)?
                .iter()
                .copied()
                .take_while(|c| *c != 0xEF)
                .collect(),
        },
        _ => Report::Other { cc, cmd: command },
    };
    Some(report)
}

/// A value with its header byte: precision (bits 7–5), scale (4–3) and size (2–0), then `size`
/// bytes, big-endian and signed. Returns the scale and the value.
pub fn number(data: &[u8]) -> Option<(u8, f64)> {
    let (&head, rest) = data.split_first()?;
    let precision = i32::from(head >> 5);
    let scale = head >> 3 & 0x03;
    let size = usize::from(head & 0x07);
    let raw: i64 = match (size, rest) {
        (1, [a, ..]) => i64::from(i8::from_be_bytes([*a])),
        (2, [a, b, ..]) => i64::from(i16::from_be_bytes([*a, *b])),
        (4, [a, b, c, d, ..]) => i64::from(i32::from_be_bytes([*a, *b, *c, *d])),
        _ => return None,
    };
    #[allow(clippy::cast_precision_loss)]
    let value = raw as f64 / 10f64.powi(precision);
    Some((scale, value))
}

// Commands enbygg sends.

pub fn basic_set(value: u8) -> Vec<u8> {
    vec![id::BASIC, 0x01, value]
}

pub fn basic_get() -> Vec<u8> {
    vec![id::BASIC, 0x02]
}

pub fn switch_binary_set(on: bool) -> Vec<u8> {
    vec![id::SWITCH_BINARY, 0x01, if on { 0xFF } else { 0x00 }]
}

pub fn switch_binary_get() -> Vec<u8> {
    vec![id::SWITCH_BINARY, 0x02]
}

/// `level`: 0 off, 1–99, or 0xFF for "on at the last level".
pub fn switch_multilevel_set(level: u8) -> Vec<u8> {
    vec![id::SWITCH_MULTILEVEL, 0x01, level]
}

pub fn switch_multilevel_get() -> Vec<u8> {
    vec![id::SWITCH_MULTILEVEL, 0x02]
}

pub fn sensor_binary_get() -> Vec<u8> {
    vec![id::SENSOR_BINARY, 0x02]
}

pub fn sensor_multilevel_supported_get() -> Vec<u8> {
    vec![id::SENSOR_MULTILEVEL, 0x01]
}

/// Version 1 devices ignore the type and answer with their one sensor.
pub fn sensor_multilevel_get(kind: Option<u8>) -> Vec<u8> {
    match kind {
        Some(k) => vec![id::SENSOR_MULTILEVEL, 0x04, k, 0x00],
        None => vec![id::SENSOR_MULTILEVEL, 0x04],
    }
}

pub fn meter_supported_get() -> Vec<u8> {
    vec![id::METER, 0x03]
}

/// `scale` 0–7 (version 2+; version 1 devices ignore it), or 8+ for Scale 2 (version 4).
pub fn meter_get(scale: Option<u8>) -> Vec<u8> {
    match scale {
        Some(s @ 0..=6) => vec![id::METER, 0x01, s << 3],
        Some(s) => vec![id::METER, 0x01, 7 << 3, s.saturating_sub(8)],
        None => vec![id::METER, 0x01],
    }
}

pub fn battery_get() -> Vec<u8> {
    vec![id::BATTERY, 0x02]
}

pub fn manufacturer_specific_get() -> Vec<u8> {
    vec![id::MANUFACTURER_SPECIFIC, 0x04]
}

pub fn end_point_get() -> Vec<u8> {
    vec![id::MULTI_CHANNEL, 0x07]
}

pub fn capability_get(endpoint: u8) -> Vec<u8> {
    vec![id::MULTI_CHANNEL, 0x09, endpoint & 0x7F]
}

/// `cmd` for one endpoint of a device.
pub fn to_endpoint(endpoint: u8, cmd: &[u8]) -> Vec<u8> {
    if endpoint == 0 {
        return cmd.to_vec();
    }
    let mut out = vec![id::MULTI_CHANNEL, 0x0D, 0x00, endpoint & 0x7F];
    out.extend_from_slice(cmd);
    out
}

/// Put the controller in the device's lifeline (association group 1), so the device reports
/// changes to it. With Multi Channel Association, as node and endpoint 0, so endpoints' reports
/// come with their endpoint.
pub fn lifeline(controller: u8, multi_channel: bool) -> Vec<u8> {
    if multi_channel {
        vec![
            id::MULTI_CHANNEL_ASSOCIATION,
            0x01,
            0x01,
            0x00,
            controller,
            0x00,
        ]
    } else {
        vec![id::ASSOCIATION, 0x01, 0x01, controller]
    }
}

pub fn wake_up_interval_get() -> Vec<u8> {
    vec![id::WAKE_UP, 0x05]
}

/// Wake up every `seconds` (24 bits) and tell `node`.
pub fn wake_up_interval_set(seconds: u32, node: u8) -> Vec<u8> {
    let [_, a, b, c] = seconds.min(0xFF_FFFF).to_be_bytes();
    vec![id::WAKE_UP, 0x04, a, b, c, node]
}

pub fn wake_up_no_more_information() -> Vec<u8> {
    vec![id::WAKE_UP, 0x08]
}

/// The answer to a Supervision Get: success, done.
pub fn supervision_report(session: u8) -> Vec<u8> {
    vec![id::SUPERVISION, 0x02, session & 0x3F, 0xFF, 0x00]
}
