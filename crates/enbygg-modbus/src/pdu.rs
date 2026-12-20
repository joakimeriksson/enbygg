//! Protocol data units: a function code and its data.

use core::fmt;

/// The longest PDU Modbus allows (256-byte RTU frame minus address and CRC).
pub const MAX_PDU: usize = 253;
/// Most registers one read may ask for.
pub const MAX_READ_REGISTERS: u16 = 125;
/// Most coils or discrete inputs one read may ask for.
pub const MAX_READ_BITS: u16 = 2000;
/// Most registers one write may carry.
pub const MAX_WRITE_REGISTERS: u16 = 123;
/// Most coils one write may carry.
pub const MAX_WRITE_BITS: u16 = 1968;

pub const READ_COILS: u8 = 0x01;
pub const READ_DISCRETE_INPUTS: u8 = 0x02;
pub const READ_HOLDING_REGISTERS: u8 = 0x03;
pub const READ_INPUT_REGISTERS: u8 = 0x04;
pub const WRITE_SINGLE_COIL: u8 = 0x05;
pub const WRITE_SINGLE_REGISTER: u8 = 0x06;
pub const WRITE_MULTIPLE_COILS: u8 = 0x0F;
pub const WRITE_MULTIPLE_REGISTERS: u8 = 0x10;

/// The four Modbus data tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Table {
    /// Read/write bits.
    Coils,
    /// Read-only bits.
    DiscreteInputs,
    /// Read/write 16-bit registers.
    Holding,
    /// Read-only 16-bit registers.
    Input,
}

impl Table {
    /// The function code that reads this table.
    pub fn read_function(self) -> u8 {
        match self {
            Table::Coils => READ_COILS,
            Table::DiscreteInputs => READ_DISCRETE_INPUTS,
            Table::Holding => READ_HOLDING_REGISTERS,
            Table::Input => READ_INPUT_REGISTERS,
        }
    }

    pub fn is_bits(self) -> bool {
        matches!(self, Table::Coils | Table::DiscreteInputs)
    }

    /// The most items one read may ask for.
    pub fn max_read(self) -> u16 {
        if self.is_bits() {
            MAX_READ_BITS
        } else {
            MAX_READ_REGISTERS
        }
    }
}

/// A request, as a client sends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Read {
        table: Table,
        address: u16,
        count: u16,
    },
    WriteCoil {
        address: u16,
        on: bool,
    },
    WriteRegister {
        address: u16,
        value: u16,
    },
    WriteRegisters {
        address: u16,
        values: &'a [u16],
    },
    WriteCoils {
        address: u16,
        values: &'a [bool],
    },
}

impl Request<'_> {
    /// The function code this request uses.
    pub fn function(&self) -> u8 {
        match self {
            Request::Read { table, .. } => table.read_function(),
            Request::WriteCoil { .. } => WRITE_SINGLE_COIL,
            Request::WriteRegister { .. } => WRITE_SINGLE_REGISTER,
            Request::WriteRegisters { .. } => WRITE_MULTIPLE_REGISTERS,
            Request::WriteCoils { .. } => WRITE_MULTIPLE_COILS,
        }
    }

    /// The length of the PDU [`encode_request`] writes.
    pub fn encoded_len(&self) -> usize {
        match self {
            Request::Read { .. } | Request::WriteCoil { .. } | Request::WriteRegister { .. } => 5,
            Request::WriteRegisters { values, .. } => 6 + values.len() * 2,
            Request::WriteCoils { values, .. } => 6 + values.len().div_ceil(8),
        }
    }

    /// The length of a normal (not exception) reply's PDU.
    pub fn response_len(&self) -> usize {
        match self {
            Request::Read { table, count, .. } => {
                let n = usize::from(*count);
                2 + if table.is_bits() {
                    n.div_ceil(8)
                } else {
                    n * 2
                }
            }
            _ => 5,
        }
    }
}

/// A Modbus exception code, as a server reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exception(pub u8);

impl Exception {
    pub const ILLEGAL_FUNCTION: Exception = Exception(0x01);
    pub const ILLEGAL_DATA_ADDRESS: Exception = Exception(0x02);
    pub const ILLEGAL_DATA_VALUE: Exception = Exception(0x03);
    pub const SERVER_DEVICE_FAILURE: Exception = Exception(0x04);
    pub const ACKNOWLEDGE: Exception = Exception(0x05);
    pub const SERVER_DEVICE_BUSY: Exception = Exception(0x06);
    pub const GATEWAY_PATH_UNAVAILABLE: Exception = Exception(0x0A);
    pub const GATEWAY_TARGET_FAILED: Exception = Exception(0x0B);

    /// What the code means, in words.
    pub fn describe(self) -> &'static str {
        match self.0 {
            0x01 => "the device does not support this function",
            0x02 => "the device has no such address",
            0x03 => "the device refused the value",
            0x04 => "the device reported an internal failure",
            0x05 => "the device accepted the request and is still working on it",
            0x06 => "the device is busy",
            0x0A => "the gateway has no path to that unit",
            0x0B => {
                "the gateway got no answer from that unit (check its address, speed and wiring)"
            }
            _ => "the device reported an unknown exception",
        }
    }
}

impl fmt::Display for Exception {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "exception {}: {}", self.0, self.describe())
    }
}

/// Why a PDU or frame could not be built or understood.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The other side answered with an exception.
    Exception(Exception),
    /// The output buffer is too small.
    BufferTooSmall,
    /// A count is zero or above what one request may carry.
    BadCount,
    /// The reply is shorter or longer than its function code and counts say.
    BadLength,
    /// The reply is for a different function than the request.
    WrongFunction { expected: u8, got: u8 },
    /// The reply echoes a different address, value or count than the request.
    Mismatch,
    /// RTU only: the CRC does not match.
    BadCrc,
    /// TCP only: the header is not Modbus (protocol id not 0, or a bad length).
    BadHeader,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Exception(e) => e.fmt(f),
            Error::BufferTooSmall => f.write_str("buffer too small"),
            Error::BadCount => f.write_str("count is zero or too large for one request"),
            Error::BadLength => f.write_str("reply has the wrong length"),
            Error::WrongFunction { expected, got } => {
                write!(
                    f,
                    "expected a reply to function {expected}, got function {got}"
                )
            }
            Error::Mismatch => f.write_str("reply does not echo the request"),
            Error::BadCrc => f.write_str("CRC mismatch"),
            Error::BadHeader => f.write_str("not a Modbus TCP header"),
        }
    }
}

/// Big-endian 16-bit words, borrowed from a PDU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Words<'a>(&'a [u8]);

impl<'a> Words<'a> {
    /// `bytes` must have an even length; a trailing odd byte is ignored.
    pub fn new(bytes: &'a [u8]) -> Self {
        Words(&bytes[..bytes.len() & !1])
    }

    pub fn len(&self) -> usize {
        self.0.len() / 2
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<u16> {
        let b = self.0.get(i * 2..i * 2 + 2)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn iter(&self) -> impl Iterator<Item = u16> + 'a {
        self.0
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_be_bytes(*b))
    }
}

/// Packed bits, least significant bit first, borrowed from a PDU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bits<'a> {
    bytes: &'a [u8],
    count: usize,
}

impl<'a> Bits<'a> {
    pub fn new(bytes: &'a [u8], count: usize) -> Self {
        Bits {
            bytes,
            count: count.min(bytes.len() * 8),
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn get(&self, i: usize) -> Option<bool> {
        (i < self.count).then(|| self.bytes[i / 8] & (1 << (i % 8)) != 0)
    }

    pub fn iter(&self) -> impl Iterator<Item = bool> + 'a {
        let Bits { bytes, count } = *self;
        (0..count).map(move |i| bytes[i / 8] & (1 << (i % 8)) != 0)
    }
}

/// A parsed reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response<'a> {
    /// Values read from a register table.
    Registers(Words<'a>),
    /// Values read from coils or discrete inputs.
    Bits(Bits<'a>),
    /// A write was accepted.
    Written,
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) -> Result<(), Error> {
    out.get_mut(at..at + bytes.len())
        .ok_or(Error::BufferTooSmall)?
        .copy_from_slice(bytes);
    Ok(())
}

fn be(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}

/// Write a request's PDU into `out`, returning its length.
pub fn encode_request(req: &Request<'_>, out: &mut [u8]) -> Result<usize, Error> {
    let f = req.function();
    match *req {
        Request::Read {
            table,
            address,
            count,
        } => {
            if count == 0 || count > table.max_read() {
                return Err(Error::BadCount);
            }
            put(out, 0, &[f])?;
            put(out, 1, &be(address))?;
            put(out, 3, &be(count))?;
        }
        Request::WriteCoil { address, on } => {
            put(out, 0, &[f])?;
            put(out, 1, &be(address))?;
            put(out, 3, &be(if on { 0xFF00 } else { 0x0000 }))?;
        }
        Request::WriteRegister { address, value } => {
            put(out, 0, &[f])?;
            put(out, 1, &be(address))?;
            put(out, 3, &be(value))?;
        }
        Request::WriteRegisters { address, values } => {
            let n = values.len();
            if n == 0 || n > usize::from(MAX_WRITE_REGISTERS) {
                return Err(Error::BadCount);
            }
            put(out, 0, &[f])?;
            put(out, 1, &be(address))?;
            put(out, 3, &be(n as u16))?;
            put(out, 5, &[(n * 2) as u8])?;
            for (i, v) in values.iter().enumerate() {
                put(out, 6 + i * 2, &be(*v))?;
            }
        }
        Request::WriteCoils { address, values } => {
            let n = values.len();
            if n == 0 || n > usize::from(MAX_WRITE_BITS) {
                return Err(Error::BadCount);
            }
            let bytes = n.div_ceil(8);
            put(out, 0, &[f])?;
            put(out, 1, &be(address))?;
            put(out, 3, &be(n as u16))?;
            put(out, 5, &[bytes as u8])?;
            let packed = out.get_mut(6..6 + bytes).ok_or(Error::BufferTooSmall)?;
            packed.fill(0);
            for (i, on) in values.iter().enumerate() {
                if *on {
                    packed[i / 8] |= 1 << (i % 8);
                }
            }
        }
    }
    Ok(req.encoded_len())
}

fn word(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

/// Parse the reply `pdu` to `req`, checking that it answers it.
pub fn parse_response<'a>(req: &Request<'_>, pdu: &'a [u8]) -> Result<Response<'a>, Error> {
    let f = req.function();
    let got = *pdu.first().ok_or(Error::BadLength)?;
    if got == f | 0x80 {
        let code = *pdu.get(1).ok_or(Error::BadLength)?;
        return Err(Error::Exception(Exception(code)));
    }
    if got != f {
        return Err(Error::WrongFunction { expected: f, got });
    }
    match *req {
        Request::Read { table, count, .. } => {
            let n = usize::from(*pdu.get(1).ok_or(Error::BadLength)?);
            let data = pdu.get(2..).ok_or(Error::BadLength)?;
            if data.len() != n || pdu.len() != req.response_len() {
                return Err(Error::BadLength);
            }
            Ok(if table.is_bits() {
                Response::Bits(Bits::new(data, usize::from(count)))
            } else {
                Response::Registers(Words::new(data))
            })
        }
        Request::WriteCoil { address, on } => {
            check_echo(pdu, address, if on { 0xFF00 } else { 0 })?;
            Ok(Response::Written)
        }
        Request::WriteRegister { address, value } => {
            check_echo(pdu, address, value)?;
            Ok(Response::Written)
        }
        Request::WriteRegisters { address, values } => {
            check_echo(pdu, address, values.len() as u16)?;
            Ok(Response::Written)
        }
        Request::WriteCoils { address, values } => {
            check_echo(pdu, address, values.len() as u16)?;
            Ok(Response::Written)
        }
    }
}

fn check_echo(pdu: &[u8], address: u16, value: u16) -> Result<(), Error> {
    if pdu.len() != 5 {
        return Err(Error::BadLength);
    }
    if word(pdu, 1) != Some(address) || word(pdu, 3) != Some(value) {
        return Err(Error::Mismatch);
    }
    Ok(())
}

/// A request, as a server receives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerRequest<'a> {
    Read {
        table: Table,
        address: u16,
        count: u16,
    },
    WriteCoil {
        address: u16,
        on: bool,
    },
    WriteRegister {
        address: u16,
        value: u16,
    },
    WriteRegisters {
        address: u16,
        values: Words<'a>,
    },
    WriteCoils {
        address: u16,
        values: Bits<'a>,
    },
}

/// Parse a request PDU. An `Err` is the exception to answer with.
pub fn parse_request(pdu: &[u8]) -> Result<ServerRequest<'_>, Exception> {
    let f = *pdu.first().ok_or(Exception::ILLEGAL_DATA_VALUE)?;
    let w = |at| word(pdu, at).ok_or(Exception::ILLEGAL_DATA_VALUE);
    let table = match f {
        READ_COILS => Some(Table::Coils),
        READ_DISCRETE_INPUTS => Some(Table::DiscreteInputs),
        READ_HOLDING_REGISTERS => Some(Table::Holding),
        READ_INPUT_REGISTERS => Some(Table::Input),
        _ => None,
    };
    if let Some(table) = table {
        if pdu.len() != 5 {
            return Err(Exception::ILLEGAL_DATA_VALUE);
        }
        let (address, count) = (w(1)?, w(3)?);
        if count == 0 || count > table.max_read() {
            return Err(Exception::ILLEGAL_DATA_VALUE);
        }
        if u32::from(address) + u32::from(count) > 0x1_0000 {
            return Err(Exception::ILLEGAL_DATA_ADDRESS);
        }
        return Ok(ServerRequest::Read {
            table,
            address,
            count,
        });
    }
    match f {
        WRITE_SINGLE_COIL => {
            if pdu.len() != 5 {
                return Err(Exception::ILLEGAL_DATA_VALUE);
            }
            let on = match w(3)? {
                0xFF00 => true,
                0x0000 => false,
                _ => return Err(Exception::ILLEGAL_DATA_VALUE),
            };
            Ok(ServerRequest::WriteCoil { address: w(1)?, on })
        }
        WRITE_SINGLE_REGISTER => {
            if pdu.len() != 5 {
                return Err(Exception::ILLEGAL_DATA_VALUE);
            }
            Ok(ServerRequest::WriteRegister {
                address: w(1)?,
                value: w(3)?,
            })
        }
        WRITE_MULTIPLE_REGISTERS | WRITE_MULTIPLE_COILS => {
            let (address, count) = (w(1)?, w(3)?);
            let bytes = usize::from(*pdu.get(5).ok_or(Exception::ILLEGAL_DATA_VALUE)?);
            let data = pdu.get(6..).ok_or(Exception::ILLEGAL_DATA_VALUE)?;
            let n = usize::from(count);
            let (max, need) = if f == WRITE_MULTIPLE_REGISTERS {
                (MAX_WRITE_REGISTERS, n * 2)
            } else {
                (MAX_WRITE_BITS, n.div_ceil(8))
            };
            if count == 0 || count > max || bytes != need || data.len() != need {
                return Err(Exception::ILLEGAL_DATA_VALUE);
            }
            if u32::from(address) + u32::from(count) > 0x1_0000 {
                return Err(Exception::ILLEGAL_DATA_ADDRESS);
            }
            Ok(if f == WRITE_MULTIPLE_REGISTERS {
                ServerRequest::WriteRegisters {
                    address,
                    values: Words::new(data),
                }
            } else {
                ServerRequest::WriteCoils {
                    address,
                    values: Bits::new(data, n),
                }
            })
        }
        _ => Err(Exception::ILLEGAL_FUNCTION),
    }
}

/// The function code of a request PDU, for answering it.
pub fn request_function(pdu: &[u8]) -> u8 {
    pdu.first().copied().unwrap_or(0)
}

/// Answer `function` with an exception.
pub fn encode_exception(function: u8, e: Exception, out: &mut [u8]) -> Result<usize, Error> {
    put(out, 0, &[function | 0x80, e.0])?;
    Ok(2)
}

/// Answer a register read with `values`.
pub fn encode_registers(
    function: u8,
    values: impl IntoIterator<Item = u16>,
    out: &mut [u8],
) -> Result<usize, Error> {
    let mut n = 0;
    for v in values {
        put(out, 2 + n * 2, &be(v))?;
        n += 1;
    }
    if n == 0 || n > usize::from(MAX_READ_REGISTERS) {
        return Err(Error::BadCount);
    }
    put(out, 0, &[function, (n * 2) as u8])?;
    Ok(2 + n * 2)
}

/// Answer a coil or discrete-input read with `values`.
pub fn encode_bits(
    function: u8,
    values: impl IntoIterator<Item = bool>,
    out: &mut [u8],
) -> Result<usize, Error> {
    let mut n = 0;
    for on in values {
        let at = 2 + n / 8;
        if n % 8 == 0 {
            put(out, at, &[0])?;
        }
        if on {
            out[at] |= 1 << (n % 8);
        }
        n += 1;
    }
    if n == 0 || n > usize::from(MAX_READ_BITS) {
        return Err(Error::BadCount);
    }
    let bytes = n.div_ceil(8);
    put(out, 0, &[function, bytes as u8])?;
    Ok(2 + bytes)
}

/// Answer a write: single writes echo address and value, multiple writes address and count.
pub fn encode_write_ack(
    function: u8,
    address: u16,
    value_or_count: u16,
    out: &mut [u8],
) -> Result<usize, Error> {
    put(out, 0, &[function])?;
    put(out, 1, &be(address))?;
    put(out, 3, &be(value_or_count))?;
    Ok(5)
}
