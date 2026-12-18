//! DSMR telegrams, as sent by P1 and HAN ports (Dutch/Belgian DSMR, Swedish and Norwegian HAN in
//! P1 format, ESMR 5).
//!
//! ```text
//! /ELL5\253833635_A
//!
//! 0-0:1.0.0(231218120000W)
//! 1-0:1.8.0(00006678.394*kWh)
//! 1-0:1.7.0(0001.234*kW)
//! …
//! !7945
//! ```
//!
//! A telegram runs from `/` to `!`, followed by a CRC-16 (ARC: polynomial 0xA001, reflected,
//! initial 0) over those bytes, as four hex digits. DSMR 2.2 meters send no CRC.

/// Longest telegram kept; anything bigger is noise, not a meter.
const MAX_TELEGRAM: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Telegram {
    /// The identification line, without the `/`: `ELL5\253833635_A`.
    pub header: String,
    pub lines: Vec<Line>,
    pub crc: Crc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crc {
    Valid,
    /// DSMR 2.2 and some HAN meters send none.
    Absent,
    Invalid {
        sent: u16,
        computed: u16,
    },
}

/// `1-0:1.8.0(00006678.394*kWh)`: an OBIS code and its parenthesised values.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub obis: String,
    pub values: Vec<String>,
}

impl Line {
    /// The last value as a number and its unit: `(6678.394, Some("kWh"))`.
    pub fn number(&self) -> Option<(f64, Option<&str>)> {
        let v = self.values.last()?;
        let (num, unit) = match v.split_once('*') {
            Some((n, u)) => (n, Some(u.trim())),
            None => (v.as_str(), None),
        };
        let n: f64 = num.trim().parse().ok()?;
        n.is_finite().then_some((n, unit))
    }
}

impl Telegram {
    pub fn line(&self, obis: &str) -> Option<&Line> {
        self.lines.iter().find(|l| l.obis == obis)
    }
}

/// CRC-16/ARC.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// Collects bytes from the meter and hands out whole telegrams.
#[derive(Debug, Default)]
pub struct Reader {
    buf: Vec<u8>,
}

impl Reader {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        if self.buf.len() > MAX_TELEGRAM {
            // Keep only from the newest start marker: a telegram never gets this long.
            match self.buf.iter().rposition(|&b| b == b'/') {
                Some(i) if i > 0 => {
                    self.buf.drain(..i);
                }
                _ => self.buf.clear(),
            }
            if self.buf.len() > MAX_TELEGRAM {
                self.buf.clear();
            }
        }
    }

    /// The next complete telegram, if one has arrived.
    pub fn next_telegram(&mut self) -> Option<Telegram> {
        let Some(first) = self.buf.iter().position(|&b| b == b'/') else {
            self.buf.clear();
            return None;
        };
        self.buf.drain(..first);
        let bang = self.buf.iter().position(|&b| b == b'!')?;
        // The CRC (if any) ends at the line break after `!`.
        let after = &self.buf[bang + 1..];
        let end = match after.iter().position(|&b| b == b'\n') {
            Some(nl) => bang + 1 + nl + 1,
            None if after.len() > 8 => bang + 1 + 4,
            None => return None,
        };
        // A telegram cut short by a reconnect leaves a stray start: use the last `/` before
        // the end marker (values never contain one).
        let start = self.buf[..bang]
            .iter()
            .rposition(|&b| b == b'/')
            .unwrap_or(0);
        let body = &self.buf[start..=bang];
        let crc_text = String::from_utf8_lossy(&self.buf[bang + 1..end]);
        let crc_text = crc_text.trim();
        let crc = if crc_text.is_empty() {
            Crc::Absent
        } else {
            let computed = crc16(body);
            match u16::from_str_radix(crc_text, 16) {
                Ok(sent) if sent == computed => Crc::Valid,
                Ok(sent) => Crc::Invalid { sent, computed },
                Err(_) => Crc::Invalid { sent: 0, computed },
            }
        };
        let text = String::from_utf8_lossy(body).into_owned();
        self.buf.drain(..end);
        Some(parse(&text, crc))
    }
}

fn parse(text: &str, crc: Crc) -> Telegram {
    let mut lines_iter = text.lines();
    let header = lines_iter
        .next()
        .unwrap_or_default()
        .trim_start_matches('/')
        .trim()
        .to_string();
    let mut lines: Vec<Line> = Vec::new();
    for raw in lines_iter {
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with('!') {
            continue;
        }
        // DSMR 2.2 wraps the gas reading onto a line of its own: `(00123.456)`.
        if raw.starts_with('(') {
            if let Some(last) = lines.last_mut() {
                last.values.extend(groups(raw));
            }
            continue;
        }
        let Some(open) = raw.find('(') else { continue };
        lines.push(Line {
            obis: raw[..open].trim().to_string(),
            values: groups(&raw[open..]),
        });
    }
    Telegram { header, lines, crc }
}

fn groups(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for c in s.chars() {
        match (c, cur.as_mut()) {
            ('(', None) => cur = Some(String::new()),
            (')', Some(_)) => out.extend(cur.take()),
            (c, Some(v)) => v.push(c),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a telegram with a correct CRC from its lines.
    pub fn telegram(lines: &[&str]) -> String {
        let mut body = String::from("/ELL5\\253833635_A\r\n\r\n");
        for l in lines {
            body.push_str(l);
            body.push_str("\r\n");
        }
        body.push('!');
        format!("{body}{:04X}\r\n", crc16(body.as_bytes()))
    }

    #[test]
    fn crc_is_arc() {
        // The standard check value for CRC-16/ARC.
        assert_eq!(crc16(b"123456789"), 0xBB3D);
    }

    #[test]
    fn reads_split_and_noisy_input() {
        let t = telegram(&["1-0:1.8.0(00006678.394*kWh)", "1-0:1.7.0(0001.234*kW)"]);
        let mut r = Reader::default();
        r.push(b"garbage before the start ");
        let (a, b) = t.as_bytes().split_at(30);
        r.push(a);
        assert_eq!(r.next_telegram(), None);
        r.push(b);
        let got = r.next_telegram().unwrap();
        assert_eq!(got.crc, Crc::Valid);
        assert_eq!(got.header, "ELL5\\253833635_A");
        assert_eq!(
            got.line("1-0:1.8.0").and_then(Line::number),
            Some((6678.394, Some("kWh")))
        );
        assert_eq!(r.next_telegram(), None);

        // One flipped digit fails the CRC.
        let bad = t.replace("1.234", "1.235");
        r.push(bad.as_bytes());
        assert!(matches!(
            r.next_telegram().unwrap().crc,
            Crc::Invalid { .. }
        ));

        // A telegram cut short, then a whole one.
        r.push(&t.as_bytes()[..40]);
        r.push(t.as_bytes());
        assert_eq!(r.next_telegram().unwrap().crc, Crc::Valid);

        // Two telegrams in one read.
        r.push(format!("{t}{t}").as_bytes());
        assert!(r.next_telegram().is_some());
        assert!(r.next_telegram().is_some());
        assert!(r.next_telegram().is_none());
    }

    #[test]
    fn dsmr22_without_crc_and_wrapped_gas() {
        let t = "/ISk5\\2ME382-1003\r\n\r\n1-0:1.8.1(00721.000*kWh)\r\n0-1:24.3.0(120517020000)(08)(60)(1)(0-1:24.2.1)(m3)\r\n(00644.112)\r\n!\r\n";
        let mut r = Reader::default();
        r.push(t.as_bytes());
        let got = r.next_telegram().unwrap();
        assert_eq!(got.crc, Crc::Absent);
        let gas = got.line("0-1:24.3.0").unwrap();
        assert_eq!(gas.values.last().map(String::as_str), Some("00644.112"));
    }

    #[test]
    fn oversized_noise_is_dropped() {
        let mut r = Reader::default();
        r.push(&vec![b'x'; MAX_TELEGRAM + 10]);
        assert_eq!(r.next_telegram(), None);
        let t = telegram(&["1-0:1.7.0(0001.000*kW)"]);
        r.push(t.as_bytes());
        assert!(r.next_telegram().is_some());
    }
}
