//! Serial API framing.
//!
//! A data frame is `SOF, length, type, function, payload…, checksum`: `length` counts type,
//! function, payload and checksum; `type` is 0x00 for a request and 0x01 for a response; the
//! checksum is 0xFF XOR every byte from `length` to the end of the payload. Each side answers a
//! data frame with one byte: ACK when it is good, NAK when the checksum is wrong. CAN means the
//! stick dropped our frame because it was sending one itself; we send ours again.

pub const SOF: u8 = 0x01;
pub const ACK: u8 = 0x06;
pub const NAK: u8 = 0x15;
pub const CAN: u8 = 0x18;

/// The largest data frame: the length byte is one byte.
pub const MAX_FRAME: usize = 257;

/// The Serial API's receive time-out: a frame not complete this long after it began is dropped
/// (see [`Parser::timed_out`]).
pub const RX_TIMEOUT_MS: u64 = 1_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Request,
    Response,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Ack,
    Nak,
    Can,
    Data {
        kind: Kind,
        func: u8,
        payload: Vec<u8>,
    },
}

/// A request from the host to the stick: `func` with `payload`, framed.
pub fn request(func: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(SOF);
    // Type, function, payload and checksum. A payload over 252 bytes does not fit; callers build
    // short ones, so it is cut rather than wrapped around.
    let body = payload.len().min(MAX_FRAME - 5);
    out.push(u8::try_from(body + 3).unwrap_or(u8::MAX));
    out.push(0x00);
    out.push(func);
    out.extend_from_slice(&payload[..body]);
    out.push(checksum(&out[1..]));
    out
}

/// 0xFF XOR every byte.
pub fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0xFF, |c, b| c ^ b)
}

/// What [`Parser::push`] found in the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Frame(Frame),
    /// A data frame with a wrong checksum or impossible length: answer NAK.
    Corrupt,
}

/// Splits a byte stream into frames. Bytes that belong to no frame are skipped.
///
/// A SOF byte from noise looks like the start of a frame. So a frame with a wrong checksum is
/// not skipped whole: the search starts again at the byte after its SOF, and finds the real
/// frames among what was taken for its body. A frame start whose rest never comes is dropped
/// with [`Parser::timed_out`].
#[derive(Debug, Default)]
pub struct Parser {
    buf: Vec<u8>,
    /// The frame waiting for its rest began with the last bytes added.
    started: bool,
}

impl Parser {
    /// Add `bytes` and return every complete frame in them. A data frame cut off at the end
    /// waits for the rest.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Parsed> {
        let fresh = self.buf.is_empty();
        self.buf.extend_from_slice(bytes);
        self.parse(fresh)
    }

    /// A frame is waiting for its rest.
    pub fn waiting(&self) -> bool {
        !self.buf.is_empty()
    }

    /// The frame waiting for its rest began in the last [`Parser::push`]: its receive time-out
    /// starts now.
    pub fn started(&self) -> bool {
        self.started
    }

    /// The frame waiting for its rest took longer than [`RX_TIMEOUT_MS`]: drop its SOF, and
    /// return the frames in what came after it.
    pub fn timed_out(&mut self) -> Vec<Parsed> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        self.buf.remove(0);
        self.parse(true)
    }

    fn parse(&mut self, fresh: bool) -> Vec<Parsed> {
        let mut out = Vec::new();
        let mut at = 0;
        // Bytes before this were taken for the body of a frame that turned out corrupt: only a
        // SOF among them starts something, and a corrupt one is not reported again.
        let mut suspect = 0;
        while at < self.buf.len() {
            let b = self.buf[at];
            if at < suspect && b != SOF {
                at += 1;
                continue;
            }
            match b {
                ACK => {
                    out.push(Parsed::Frame(Frame::Ack));
                    at += 1;
                }
                NAK => {
                    out.push(Parsed::Frame(Frame::Nak));
                    at += 1;
                }
                CAN => {
                    out.push(Parsed::Frame(Frame::Can));
                    at += 1;
                }
                SOF => {
                    let Some(&len) = self.buf.get(at + 1) else {
                        break;
                    };
                    let len = usize::from(len);
                    if len < 3 {
                        if at >= suspect {
                            out.push(Parsed::Corrupt);
                        }
                        at += 1;
                        continue;
                    }
                    let end = at + 2 + len;
                    if end > self.buf.len() {
                        break;
                    }
                    let frame = &self.buf[at + 1..end];
                    let (body, sum) = frame.split_at(frame.len() - 1);
                    if checksum(body) != sum[0] {
                        if at >= suspect {
                            out.push(Parsed::Corrupt);
                        }
                        suspect = suspect.max(end);
                        at += 1;
                        continue;
                    }
                    let kind = if body[1] == 0x01 {
                        Kind::Response
                    } else {
                        Kind::Request
                    };
                    out.push(Parsed::Frame(Frame::Data {
                        kind,
                        func: body[2],
                        payload: body[3..].to_vec(),
                    }));
                    at = end;
                }
                // Noise, or the middle of a frame we joined late.
                _ => at += 1,
            }
        }
        self.buf.drain(..at);
        self.started = !self.buf.is_empty() && (fresh || at > 0);
        out
    }

    /// Forget a partial frame (after a reconnect).
    pub fn clear(&mut self) {
        self.buf.clear();
        self.started = false;
    }
}
