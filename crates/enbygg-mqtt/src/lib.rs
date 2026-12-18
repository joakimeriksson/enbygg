//! MQTT 3.1.1 without I/O: packets, a streaming decoder, and topic filters.
//!
//! Both halves of enbygg's MQTT support use it: the embedded broker (server side) and the MQTT
//! plugin (client side, also compiled to WebAssembly). It has no dependencies and never
//! allocates more than one packet's worth of input ahead.
//!
//! ```
//! use enbygg_mqtt::{Decoder, Packet, Publish, QoS};
//!
//! let mut wire = Vec::new();
//! Packet::Publish(Publish::new("zigbee2mqtt/lamp", b"{\"state\":\"ON\"}".to_vec())).encode(&mut wire);
//!
//! let mut d = Decoder::new(1 << 20);
//! d.push(&wire[..5]); // packets may arrive in pieces
//! assert_eq!(d.next_packet().unwrap(), None);
//! d.push(&wire[5..]);
//! let Some(Packet::Publish(p)) = d.next_packet().unwrap() else { panic!() };
//! assert_eq!((p.topic.as_str(), p.qos), ("zigbee2mqtt/lamp", QoS::AtMostOnce));
//! ```

use std::fmt;

/// Delivery guarantee.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum QoS {
    #[default]
    AtMostOnce = 0,
    AtLeastOnce = 1,
    ExactlyOnce = 2,
}

impl QoS {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(QoS::AtMostOnce),
            1 => Some(QoS::AtLeastOnce),
            2 => Some(QoS::ExactlyOnce),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Will {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: QoS,
    pub retain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connect {
    pub client_id: String,
    pub keep_alive: u16,
    pub clean_session: bool,
    pub username: Option<String>,
    pub password: Option<Vec<u8>>,
    pub will: Option<Will>,
    /// 4 for MQTT 3.1.1, 3 for MQTT 3.1 (`MQIsdp`).
    pub level: u8,
}

impl Connect {
    pub fn new(client_id: &str) -> Self {
        Self {
            client_id: client_id.into(),
            keep_alive: 60,
            clean_session: true,
            username: None,
            password: None,
            will: None,
            level: 4,
        }
    }
}

/// CONNACK return codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectCode {
    Accepted = 0,
    BadProtocol = 1,
    IdRejected = 2,
    Unavailable = 3,
    BadCredentials = 4,
    NotAuthorized = 5,
}

impl ConnectCode {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Accepted,
            1 => Self::BadProtocol,
            2 => Self::IdRejected,
            3 => Self::Unavailable,
            4 => Self::BadCredentials,
            5 => Self::NotAuthorized,
            _ => return None,
        })
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::BadProtocol => "the broker does not speak MQTT 3.1.1",
            Self::IdRejected => "the broker rejected the client id",
            Self::Unavailable => "the broker is unavailable",
            Self::BadCredentials => "wrong username or password",
            Self::NotAuthorized => "not authorized",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: QoS,
    pub retain: bool,
    pub dup: bool,
    /// Set when `qos` is above 0.
    pub packet_id: Option<u16>,
}

impl Publish {
    pub fn new(topic: &str, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            topic: topic.into(),
            payload: payload.into(),
            qos: QoS::AtMostOnce,
            retain: false,
            dup: false,
            packet_id: None,
        }
    }

    pub fn retain(mut self, retain: bool) -> Self {
        self.retain = retain;
        self
    }

    /// QoS above 0 needs a packet id.
    pub fn qos(mut self, qos: QoS, packet_id: u16) -> Self {
        self.qos = qos;
        self.packet_id = (qos != QoS::AtMostOnce).then_some(packet_id);
        self
    }
}

/// SUBACK return code for a refused filter.
pub const SUBACK_FAILURE: u8 = 0x80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Connect(Connect),
    ConnAck {
        session_present: bool,
        code: ConnectCode,
    },
    Publish(Publish),
    PubAck(u16),
    PubRec(u16),
    PubRel(u16),
    PubComp(u16),
    Subscribe {
        packet_id: u16,
        filters: Vec<(String, QoS)>,
    },
    /// One code per filter: the granted QoS, or [`SUBACK_FAILURE`].
    SubAck {
        packet_id: u16,
        codes: Vec<u8>,
    },
    Unsubscribe {
        packet_id: u16,
        filters: Vec<String>,
    },
    UnsubAck(u16),
    PingReq,
    PingResp,
    Disconnect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not valid MQTT; the connection should be closed.
    Malformed(&'static str),
    /// A packet bigger than the decoder's limit.
    TooLarge(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Malformed(why) => write!(f, "malformed MQTT packet: {why}"),
            Error::TooLarge(n) => write!(f, "MQTT packet of {n} bytes is over the limit"),
        }
    }
}

impl std::error::Error for Error {}

// Encoding ------------------------------------------------------------------------------------

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    // Strings and binary fields are limited to 65535 bytes by the protocol; longer is cut.
    let n = b.len().min(usize::from(u16::MAX));
    put_u16(out, n as u16);
    out.extend_from_slice(&b[..n]);
}

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let mut byte = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            break;
        }
    }
}

impl Packet {
    /// Append the packet's bytes to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut body = Vec::new();
        let header: u8 = match self {
            Packet::Connect(c) => {
                let (name, level): (&[u8], u8) = if c.level == 3 {
                    (b"MQIsdp", 3)
                } else {
                    (b"MQTT", 4)
                };
                put_bytes(&mut body, name);
                body.push(level);
                let mut flags = 0u8;
                if c.clean_session {
                    flags |= 0x02;
                }
                if let Some(w) = &c.will {
                    flags |= 0x04 | ((w.qos as u8) << 3);
                    if w.retain {
                        flags |= 0x20;
                    }
                }
                if c.username.is_some() {
                    flags |= 0x80;
                }
                if c.password.is_some() {
                    flags |= 0x40;
                }
                body.push(flags);
                put_u16(&mut body, c.keep_alive);
                put_bytes(&mut body, c.client_id.as_bytes());
                if let Some(w) = &c.will {
                    put_bytes(&mut body, w.topic.as_bytes());
                    put_bytes(&mut body, &w.payload);
                }
                if let Some(u) = &c.username {
                    put_bytes(&mut body, u.as_bytes());
                }
                if let Some(p) = &c.password {
                    put_bytes(&mut body, p);
                }
                0x10
            }
            Packet::ConnAck {
                session_present,
                code,
            } => {
                body.push(u8::from(*session_present));
                body.push(*code as u8);
                0x20
            }
            Packet::Publish(p) => {
                put_bytes(&mut body, p.topic.as_bytes());
                if p.qos != QoS::AtMostOnce {
                    put_u16(&mut body, p.packet_id.unwrap_or(1));
                }
                body.extend_from_slice(&p.payload);
                0x30 | (u8::from(p.dup) << 3) | ((p.qos as u8) << 1) | u8::from(p.retain)
            }
            Packet::PubAck(id) => {
                put_u16(&mut body, *id);
                0x40
            }
            Packet::PubRec(id) => {
                put_u16(&mut body, *id);
                0x50
            }
            Packet::PubRel(id) => {
                put_u16(&mut body, *id);
                0x62
            }
            Packet::PubComp(id) => {
                put_u16(&mut body, *id);
                0x70
            }
            Packet::Subscribe { packet_id, filters } => {
                put_u16(&mut body, *packet_id);
                for (f, q) in filters {
                    put_bytes(&mut body, f.as_bytes());
                    body.push(*q as u8);
                }
                0x82
            }
            Packet::SubAck { packet_id, codes } => {
                put_u16(&mut body, *packet_id);
                body.extend_from_slice(codes);
                0x90
            }
            Packet::Unsubscribe { packet_id, filters } => {
                put_u16(&mut body, *packet_id);
                for f in filters {
                    put_bytes(&mut body, f.as_bytes());
                }
                0xA2
            }
            Packet::UnsubAck(id) => {
                put_u16(&mut body, *id);
                0xB0
            }
            Packet::PingReq => 0xC0,
            Packet::PingResp => 0xD0,
            Packet::Disconnect => 0xE0,
        };
        out.push(header);
        put_len(out, body.len());
        out.extend_from_slice(&body);
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode(&mut out);
        out
    }
}

// Decoding ------------------------------------------------------------------------------------

struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8, Error> {
        let (&v, rest) = self.b.split_first().ok_or(Error::Malformed("truncated"))?;
        self.b = rest;
        Ok(v)
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes([self.u8()?, self.u8()?]))
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let n = usize::from(self.u16()?);
        if self.b.len() < n {
            return Err(Error::Malformed("truncated field"));
        }
        let (v, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, Error> {
        let b = self.bytes()?;
        let s = std::str::from_utf8(b).map_err(|_| Error::Malformed("string is not UTF-8"))?;
        if s.contains('\0') {
            return Err(Error::Malformed("string contains NUL"));
        }
        Ok(s.to_string())
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.b)
    }

    fn is_empty(&self) -> bool {
        self.b.is_empty()
    }
}

/// The fixed header's remaining length: `Ok(None)` if more bytes are needed.
fn remaining_len(b: &[u8]) -> Result<Option<(usize, usize)>, Error> {
    let mut n = 0usize;
    let mut mult = 1usize;
    for (i, byte) in b.iter().enumerate().skip(1).take(4) {
        n += usize::from(byte & 0x7F) * mult;
        if byte & 0x80 == 0 {
            return Ok(Some((n, i + 1)));
        }
        mult *= 128;
    }
    if b.len() >= 5 {
        Err(Error::Malformed("remaining length over 4 bytes"))
    } else {
        Ok(None)
    }
}

/// Decode one packet from the start of `buf`: the packet and how many bytes it used, or
/// `Ok(None)` if `buf` does not hold a whole packet yet.
pub fn decode(buf: &[u8], max_size: usize) -> Result<Option<(Packet, usize)>, Error> {
    if buf.is_empty() {
        return Ok(None);
    }
    let Some((len, header)) = remaining_len(buf)? else {
        return Ok(None);
    };
    let total = header + len;
    if total > max_size {
        return Err(Error::TooLarge(total));
    }
    if buf.len() < total {
        return Ok(None);
    }
    let first = buf[0];
    let flags = first & 0x0F;
    let mut r = Reader {
        b: &buf[header..total],
    };
    let packet = match first >> 4 {
        1 => {
            let name = r.bytes()?;
            let level = r.u8()?;
            if !matches!((name, level), (b"MQTT", 4) | (b"MQIsdp", 3)) {
                // Answered with CONNACK code 1 by a broker.
                return Ok(Some((
                    Packet::Connect(Connect {
                        level: 0,
                        ..Connect::new("")
                    }),
                    total,
                )));
            }
            let cflags = r.u8()?;
            if cflags & 0x01 != 0 {
                return Err(Error::Malformed("reserved connect flag set"));
            }
            let keep_alive = r.u16()?;
            let client_id = r.string()?;
            let will = if cflags & 0x04 != 0 {
                let topic = r.string()?;
                let payload = r.bytes()?.to_vec();
                Some(Will {
                    topic,
                    payload,
                    qos: QoS::from_u8((cflags >> 3) & 0x03)
                        .ok_or(Error::Malformed("bad will QoS"))?,
                    retain: cflags & 0x20 != 0,
                })
            } else {
                None
            };
            let username = if cflags & 0x80 != 0 {
                Some(r.string()?)
            } else {
                None
            };
            let password = if cflags & 0x40 != 0 {
                Some(r.bytes()?.to_vec())
            } else {
                None
            };
            Packet::Connect(Connect {
                client_id,
                keep_alive,
                clean_session: cflags & 0x02 != 0,
                username,
                password,
                will,
                level,
            })
        }
        2 => {
            let ack = r.u8()?;
            let code = ConnectCode::from_u8(r.u8()?).ok_or(Error::Malformed("bad CONNACK code"))?;
            Packet::ConnAck {
                session_present: ack & 0x01 != 0,
                code,
            }
        }
        3 => {
            let qos = QoS::from_u8((flags >> 1) & 0x03).ok_or(Error::Malformed("bad QoS"))?;
            let topic = r.string()?;
            let packet_id = if qos != QoS::AtMostOnce {
                Some(r.u16()?)
            } else {
                None
            };
            Packet::Publish(Publish {
                topic,
                payload: r.rest().to_vec(),
                qos,
                retain: flags & 0x01 != 0,
                dup: flags & 0x08 != 0,
                packet_id,
            })
        }
        4 => Packet::PubAck(r.u16()?),
        5 => Packet::PubRec(r.u16()?),
        6 => Packet::PubRel(r.u16()?),
        7 => Packet::PubComp(r.u16()?),
        8 => {
            let packet_id = r.u16()?;
            let mut filters = Vec::new();
            while !r.is_empty() {
                let f = r.string()?;
                let q = QoS::from_u8(r.u8()? & 0x03).ok_or(Error::Malformed("bad QoS"))?;
                filters.push((f, q));
            }
            if filters.is_empty() {
                return Err(Error::Malformed("SUBSCRIBE without filters"));
            }
            Packet::Subscribe { packet_id, filters }
        }
        9 => {
            let packet_id = r.u16()?;
            Packet::SubAck {
                packet_id,
                codes: r.rest().to_vec(),
            }
        }
        10 => {
            let packet_id = r.u16()?;
            let mut filters = Vec::new();
            while !r.is_empty() {
                filters.push(r.string()?);
            }
            Packet::Unsubscribe { packet_id, filters }
        }
        11 => Packet::UnsubAck(r.u16()?),
        12 => Packet::PingReq,
        13 => Packet::PingResp,
        14 => Packet::Disconnect,
        _ => return Err(Error::Malformed("unknown packet type")),
    };
    Ok(Some((packet, total)))
}

/// Buffers bytes from a connection and yields whole packets.
#[derive(Debug)]
pub struct Decoder {
    buf: Vec<u8>,
    start: usize,
    max_size: usize,
}

impl Decoder {
    /// `max_size` caps one packet; bigger ones are an error (close the connection).
    pub fn new(max_size: usize) -> Self {
        Self {
            buf: Vec::new(),
            start: 0,
            max_size,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// The next whole packet, if one has arrived.
    pub fn next_packet(&mut self) -> Result<Option<Packet>, Error> {
        match decode(&self.buf[self.start..], self.max_size)? {
            Some((p, used)) => {
                self.start += used;
                if self.start > 64 * 1024 && self.start * 2 > self.buf.len() {
                    self.buf.drain(..self.start);
                    self.start = 0;
                }
                Ok(Some(p))
            }
            None => Ok(None),
        }
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.start = 0;
    }
}

// Topics --------------------------------------------------------------------------------------

/// A topic a message can be published to: non-empty, no wildcards.
pub fn valid_topic(topic: &str) -> bool {
    !topic.is_empty() && topic.len() <= 65535 && !topic.contains(['+', '#', '\0'])
}

/// A subscription filter: `+` stands for one level and `#` for the rest, each on its own.
pub fn valid_filter(filter: &str) -> bool {
    if filter.is_empty() || filter.len() > 65535 || filter.contains('\0') {
        return false;
    }
    let mut levels = filter.split('/').peekable();
    while let Some(l) = levels.next() {
        if l == "#" {
            return levels.peek().is_none();
        }
        if l != "+" && l.contains(['+', '#']) {
            return false;
        }
    }
    true
}

/// Does `topic` match `filter`? Topics starting with `$` are not matched by a leading
/// wildcard, as the spec says.
pub fn matches(filter: &str, topic: &str) -> bool {
    if topic.starts_with('$') && filter.starts_with(['+', '#']) {
        return false;
    }
    let mut f = filter.split('/');
    let mut t = topic.split('/');
    loop {
        match (f.next(), t.next()) {
            (Some("#"), _) => return true,
            (Some("+"), Some(_)) => {}
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn round_trip(p: Packet) {
        let wire = p.to_bytes();
        let (back, used) = decode(&wire, 1 << 20).unwrap().unwrap();
        assert_eq!(used, wire.len());
        assert_eq!(back, p);
    }

    #[test]
    fn every_packet_round_trips() {
        round_trip(Packet::Connect(Connect {
            client_id: "enbygg".into(),
            keep_alive: 30,
            clean_session: true,
            username: Some("u".into()),
            password: Some(b"p".to_vec()),
            will: Some(Will {
                topic: "homeassistant/status".into(),
                payload: b"offline".to_vec(),
                qos: QoS::AtLeastOnce,
                retain: true,
            }),
            level: 4,
        }));
        round_trip(Packet::Connect(Connect::new("")));
        round_trip(Packet::ConnAck {
            session_present: false,
            code: ConnectCode::BadCredentials,
        });
        round_trip(Packet::Publish(
            Publish::new("a/b", b"x".to_vec()).retain(true),
        ));
        round_trip(Packet::Publish(
            Publish::new("a/b", Vec::new()).qos(QoS::AtLeastOnce, 7),
        ));
        for p in [
            Packet::PubAck(1),
            Packet::PubRec(2),
            Packet::PubRel(3),
            Packet::PubComp(4),
            Packet::UnsubAck(5),
            Packet::PingReq,
            Packet::PingResp,
            Packet::Disconnect,
        ] {
            round_trip(p);
        }
        round_trip(Packet::Subscribe {
            packet_id: 9,
            filters: vec![
                ("a/+".into(), QoS::AtLeastOnce),
                ("#".into(), QoS::AtMostOnce),
            ],
        });
        round_trip(Packet::SubAck {
            packet_id: 9,
            codes: vec![1, SUBACK_FAILURE],
        });
        round_trip(Packet::Unsubscribe {
            packet_id: 3,
            filters: vec!["a/+".into()],
        });
    }

    #[test]
    fn long_payloads_and_byte_by_byte_input() {
        let big = Packet::Publish(Publish::new("t", vec![7u8; 300_000]));
        let wire = big.to_bytes();
        assert_eq!(wire[1..4], [0xE3, 0xA7, 0x12]); // 300_003 as a 3-byte length
        let mut d = Decoder::new(1 << 20);
        for b in &wire[..wire.len() - 1] {
            d.push(std::slice::from_ref(b));
            assert_eq!(d.next_packet().unwrap(), None);
        }
        d.push(&wire[wire.len() - 1..]);
        assert_eq!(d.next_packet().unwrap(), Some(big));
        let mut d = Decoder::new(1000);
        d.push(&wire);
        assert_eq!(d.next_packet(), Err(Error::TooLarge(wire.len())));
    }

    #[test]
    fn several_packets_in_one_read() {
        let mut wire = Packet::PingResp.to_bytes();
        Packet::PubAck(4).encode(&mut wire);
        let mut d = Decoder::new(100);
        d.push(&wire);
        assert_eq!(d.next_packet().unwrap(), Some(Packet::PingResp));
        assert_eq!(d.next_packet().unwrap(), Some(Packet::PubAck(4)));
        assert_eq!(d.next_packet().unwrap(), None);
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(decode(&[0xF0, 0x00], 100).is_err());
        assert!(decode(&[0x30, 0xFF, 0xFF, 0xFF, 0xFF, 0x01], usize::MAX).is_err());
        // A topic longer than its packet.
        assert!(decode(&[0x30, 0x03, 0x00, 0x09, b'a'], 100).is_err());
        // An old or unknown protocol decodes as level 0 so a broker can refuse it politely.
        let mut wire = vec![0x10, 0x0C, 0x00, 0x04];
        wire.extend_from_slice(b"MQTT");
        wire.extend_from_slice(&[5, 0x02, 0, 60, 0, 0]);
        let Some((Packet::Connect(c), _)) = decode(&wire, 100).unwrap() else {
            panic!()
        };
        assert_eq!(c.level, 0);
    }

    #[test]
    fn topic_filters() {
        assert!(matches(
            "homeassistant/+/+/config",
            "homeassistant/light/lamp/config"
        ));
        assert!(!matches(
            "homeassistant/+/+/config",
            "homeassistant/light/z/lamp/config"
        ));
        assert!(matches("zigbee2mqtt/#", "zigbee2mqtt"));
        assert!(matches("zigbee2mqtt/#", "zigbee2mqtt/bridge/state"));
        assert!(matches("#", "a/b"));
        assert!(!matches("#", "$SYS/uptime"));
        assert!(matches("$SYS/#", "$SYS/uptime"));
        assert!(matches("a/+", "a/"));
        assert!(!matches("a/b", "a/b/c"));
        assert!(valid_filter("a/+/#"));
        assert!(!valid_filter("a/#/b"));
        assert!(!valid_filter("a/b+"));
        assert!(valid_topic("a/b"));
        assert!(!valid_topic("a/+"));
    }
}
