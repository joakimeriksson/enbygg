//! Modbus TCP: a PDU behind the 7-byte MBAP header.
//!
//! ```text
//! transaction id (2) | protocol id = 0 (2) | length (2) | unit id (1) | PDU
//! ```
//! `length` counts the unit id and the PDU. TCP is a stream, so read with [`frame_len`] until
//! a whole frame is buffered, then [`parse`] it.

use crate::pdu::{self, Error, MAX_PDU, Request};

pub const HEADER_LEN: usize = 7;
pub const MAX_FRAME: usize = HEADER_LEN + MAX_PDU;
pub const DEFAULT_PORT: u16 = 502;

/// A frame: header fields and the PDU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub transaction: u16,
    pub unit: u8,
    pub pdu: &'a [u8],
}

/// Frame `pdu` with a header.
pub fn encode(transaction: u16, unit: u8, pdu: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if pdu.is_empty() || pdu.len() > MAX_PDU {
        return Err(Error::BadLength);
    }
    let total = HEADER_LEN + pdu.len();
    let out = out.get_mut(..total).ok_or(Error::BufferTooSmall)?;
    out[0..2].copy_from_slice(&transaction.to_be_bytes());
    out[2..4].copy_from_slice(&[0, 0]);
    out[4..6].copy_from_slice(&((pdu.len() + 1) as u16).to_be_bytes());
    out[6] = unit;
    out[7..].copy_from_slice(pdu);
    Ok(total)
}

/// Encode `req` as a whole frame.
pub fn encode_request(
    transaction: u16,
    unit: u8,
    req: &Request<'_>,
    out: &mut [u8],
) -> Result<usize, Error> {
    let body = out.get_mut(HEADER_LEN..).ok_or(Error::BufferTooSmall)?;
    let n = pdu::encode_request(req, body)?;
    let total = HEADER_LEN + n;
    out[0..2].copy_from_slice(&transaction.to_be_bytes());
    out[2..4].copy_from_slice(&[0, 0]);
    out[4..6].copy_from_slice(&((n + 1) as u16).to_be_bytes());
    out[6] = unit;
    Ok(total)
}

/// The length of the frame at the start of `buf`: `None` while the header is incomplete,
/// `Err` when the bytes are not Modbus TCP (drop the connection then).
pub fn frame_len(buf: &[u8]) -> Option<Result<usize, Error>> {
    if buf.len() < 6 {
        return None;
    }
    if buf[2] != 0 || buf[3] != 0 {
        return Some(Err(Error::BadHeader));
    }
    let len = usize::from(u16::from_be_bytes([buf[4], buf[5]]));
    if !(2..=MAX_PDU + 1).contains(&len) {
        return Some(Err(Error::BadHeader));
    }
    Some(Ok(6 + len))
}

/// Parse one whole frame (exactly the bytes [`frame_len`] measured).
pub fn parse(frame: &[u8]) -> Result<Frame<'_>, Error> {
    match frame_len(frame) {
        None => Err(Error::BadLength),
        Some(Err(e)) => Err(e),
        Some(Ok(n)) if n != frame.len() => Err(Error::BadLength),
        Some(Ok(_)) => Ok(Frame {
            transaction: u16::from_be_bytes([frame[0], frame[1]]),
            unit: frame[6],
            pdu: &frame[7..],
        }),
    }
}
