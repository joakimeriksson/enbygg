//! Modbus RTU: unit address, PDU and CRC-16 on a serial line (RS-485).
//!
//! RTU frames are delimited by silence (3.5 character times), not by a length field, so a
//! receiver either times gaps ([`frame_gap_us`]) or, knowing what it asked for, waits for
//! [`response_len`] bytes. Servers that frame by length use [`request_len`].

use crate::pdu::{self, Error, MAX_PDU, Request};

pub const MAX_FRAME: usize = 1 + MAX_PDU + 2;

/// CRC-16/MODBUS (poly 0xA001 reflected, init 0xFFFF). Sent low byte first.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for b in data {
        crc ^= u16::from(*b);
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

/// Frame `pdu` for `unit`.
pub fn encode(unit: u8, pdu: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if pdu.is_empty() || pdu.len() > MAX_PDU {
        return Err(Error::BadLength);
    }
    let total = 1 + pdu.len() + 2;
    let out = out.get_mut(..total).ok_or(Error::BufferTooSmall)?;
    out[0] = unit;
    out[1..1 + pdu.len()].copy_from_slice(pdu);
    let crc = crc16(&out[..total - 2]);
    out[total - 2..].copy_from_slice(&crc.to_le_bytes());
    Ok(total)
}

/// Encode `req` as a whole frame for `unit`.
pub fn encode_request(unit: u8, req: &Request<'_>, out: &mut [u8]) -> Result<usize, Error> {
    let body = out.get_mut(1..).ok_or(Error::BufferTooSmall)?;
    let n = pdu::encode_request(req, body)?;
    let total = 1 + n + 2;
    let out = out.get_mut(..total).ok_or(Error::BufferTooSmall)?;
    out[0] = unit;
    let crc = crc16(&out[..total - 2]);
    out[total - 2..].copy_from_slice(&crc.to_le_bytes());
    Ok(total)
}

/// Check a whole frame's CRC and split it into unit address and PDU.
pub fn parse(frame: &[u8]) -> Result<(u8, &[u8]), Error> {
    if frame.len() < 4 {
        return Err(Error::BadLength);
    }
    let (body, crc) = frame.split_at(frame.len() - 2);
    if crc16(body) != u16::from_le_bytes([crc[0], crc[1]]) {
        return Err(Error::BadCrc);
    }
    Ok((body[0], &body[1..]))
}

/// How long the reply to `req` will be, once its first `buf` bytes are in: `None` until enough
/// is known (an exception reply is 5 bytes; a read reply's length is in its third byte).
pub fn response_len(req: &Request<'_>, buf: &[u8]) -> Option<usize> {
    let f = *buf.get(1)?;
    if f & 0x80 != 0 {
        return Some(5);
    }
    match req {
        Request::Read { .. } => Some(3 + usize::from(*buf.get(2)?) + 2),
        _ => Some(8),
    }
}

/// How long the request at the start of `buf` is, for a server reading a serial line:
/// `None` until enough is known, `Some(0)` for a function it cannot size (resync on silence).
pub fn request_len(buf: &[u8]) -> Option<usize> {
    let f = *buf.get(1)?;
    match f {
        0x01..=0x06 => Some(8),
        0x0F | 0x10 => Some(7 + usize::from(*buf.get(6)?) + 2),
        _ => Some(0),
    }
}

/// The silence that ends a frame, in microseconds: 3.5 characters of 11 bits, and a fixed
/// 1750 µs above 19200 baud, as the Modbus serial-line spec says.
pub fn frame_gap_us(baud: u32) -> u32 {
    if baud == 0 || baud > 19_200 {
        1_750
    } else {
        (35 * 11 * 1_000_000 / 10) / baud
    }
}
