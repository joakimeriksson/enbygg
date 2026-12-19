//! Bytes on disk: varints, a bit stream, the two value encodings, CRC-32 and blocks.
//!
//! A block is a 31-byte header and a payload of entries:
//!
//! ```text
//! "EB" | kind u8 (| 0x80 when sealed) | series u32 (u32::MAX: several)
//!      | first_ts i64 | last_ts i64 | payload length u32 | CRC-32 of the payload u32
//! ```
//!
//! All integers little endian, times in milliseconds since the Unix epoch. A torn or damaged
//! block fails its length or CRC check, and reading stops there: everything before it is kept.

pub const MAGIC: [u8; 2] = *b"EB";
pub const HEADER: usize = 31;
pub const SEALED: u8 = 0x80;
pub const MULTI: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Samples = 1,
    Attrs = 2,
    Stats = 3,
}

impl Kind {
    fn from_u8(b: u8) -> Option<Self> {
        Some(match b & !SEALED {
            1 => Kind::Samples,
            2 => Kind::Attrs,
            3 => Kind::Stats,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub sealed: bool,
    pub series: u32,
    pub first_ts: i64,
    pub last_ts: i64,
    pub len: u32,
    pub crc: u32,
}

impl Header {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&MAGIC);
        out.push(self.kind as u8 | if self.sealed { SEALED } else { 0 });
        out.extend_from_slice(&self.series.to_le_bytes());
        out.extend_from_slice(&self.first_ts.to_le_bytes());
        out.extend_from_slice(&self.last_ts.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.crc.to_le_bytes());
    }

    pub fn read(b: &[u8]) -> Option<Self> {
        let b = b.get(..HEADER)?;
        if b[..2] != MAGIC {
            return None;
        }
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let i64_at = |i: usize| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[i..i + 8]);
            i64::from_le_bytes(a)
        };
        Some(Self {
            kind: Kind::from_u8(b[2])?,
            sealed: b[2] & SEALED != 0,
            series: u32_at(3),
            first_ts: i64_at(7),
            last_ts: i64_at(15),
            len: u32_at(23),
            crc: u32_at(27),
        })
    }
}

/// One block: header and payload.
pub fn block(
    kind: Kind,
    sealed: bool,
    series: u32,
    first: i64,
    last: i64,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    Header {
        kind,
        sealed,
        series,
        first_ts: first,
        last_ts: last,
        len: u32::try_from(payload.len()).unwrap_or(u32::MAX),
        crc: crc32(payload),
    }
    .write(&mut out);
    out.extend_from_slice(payload);
    out
}

/// The blocks of a file's bytes, up to the first damaged one. Returns them with their offsets,
/// and the length of the good part.
pub fn blocks(bytes: &[u8]) -> (Vec<(usize, Header)>, usize) {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(h) = bytes.get(at..).and_then(Header::read) {
        let start = at + HEADER;
        let Some(payload) = bytes.get(start..start + h.len as usize) else {
            break;
        };
        if crc32(payload) != h.crc {
            break;
        }
        out.push((at, h));
        at = start + h.len as usize;
    }
    (out, at)
}

// Integers.

pub fn put_uvar(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

pub fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

pub fn put_ivar(out: &mut Vec<u8>, v: i64) {
    put_uvar(out, zigzag(v));
}

pub fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_uvar(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// Reads what the `put_*` functions wrote. Every read checks bounds: `None` on damage.
pub struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, at: 0 }
    }

    pub fn done(&self) -> bool {
        self.at >= self.b.len()
    }

    pub fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(v)
    }

    pub fn uvar(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    pub fn ivar(&mut self) -> Option<i64> {
        self.uvar().map(unzigzag)
    }

    /// A length or count, written as a varint.
    pub fn count(&mut self) -> Option<usize> {
        usize::try_from(self.uvar()?).ok()
    }

    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.count()?;
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
}

// Times: the first absolute, then the first difference, then differences of differences.
// Regular readings (every 10 s, every 5 min) cost about a byte each.

pub fn put_times(out: &mut Vec<u8>, ts: &[i64]) {
    let mut prev = 0i64;
    let mut prev_delta = 0i64;
    for (i, &t) in ts.iter().enumerate() {
        match i {
            0 => put_ivar(out, t),
            1 => {
                prev_delta = t - prev;
                put_ivar(out, prev_delta);
            }
            _ => {
                let d = t - prev;
                put_ivar(out, d - prev_delta);
                prev_delta = d;
            }
        }
        prev = t;
    }
}

pub fn read_times(r: &mut Reader<'_>, n: usize) -> Option<Vec<i64>> {
    let mut out = Vec::with_capacity(n.min(1 << 20));
    let mut prev = 0i64;
    let mut delta = 0i64;
    for i in 0..n {
        let t = match i {
            0 => r.ivar()?,
            1 => {
                delta = r.ivar()?;
                prev.checked_add(delta)?
            }
            _ => {
                delta = delta.checked_add(r.ivar()?)?;
                prev.checked_add(delta)?
            }
        };
        out.push(t);
        prev = t;
    }
    Some(out)
}

// Values. A value is a number, or text given as an index into the entry's own string table.

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Code {
    Num(f64),
    Text(u32),
}

/// Text in the Gorilla stream: a quiet NaN with this tag and the index in its low bits.
const TEXT_TAG: u64 = 0x7FFC_0000_0000_0000;
const TEXT_MASK: u64 = 0xFFFF_FFFF_0000_0000;

fn to_bits(c: Code) -> u64 {
    match c {
        Code::Num(v) => v.to_bits(),
        Code::Text(i) => TEXT_TAG | u64::from(i),
    }
}

fn from_bits(b: u64) -> Code {
    if b & TEXT_MASK == TEXT_TAG {
        Code::Text((b & 0xFFFF_FFFF) as u32)
    } else {
        Code::Num(f64::from_bits(b))
    }
}

const POW10: [f64; 7] = [1.0, 10.0, 100.0, 1e3, 1e4, 1e5, 1e6];

/// The fewest decimals (up to 6) that hold every number exactly, if any do.
fn decimals(values: &[Code]) -> Option<u8> {
    'd: for (d, p) in POW10.iter().enumerate() {
        for c in values {
            if let Code::Num(v) = c {
                let s = (v * p).round();
                if !v.is_finite() || s.abs() >= 9.0e15 || s / p != *v {
                    continue 'd;
                }
            }
        }
        return u8::try_from(d).ok();
    }
    None
}

const MODE_GORILLA: u8 = 0;
const MODE_DECIMAL: u8 = 1;

/// A column of values: as scaled integer differences when the numbers have few decimals (most
/// sensor readings: about one byte each), else Gorilla XOR (Facebook's time-series encoding).
pub fn put_values(out: &mut Vec<u8>, values: &[Code]) {
    if let Some(d) = decimals(values) {
        out.push(MODE_DECIMAL);
        out.push(d);
        let p = POW10[usize::from(d)];
        let mut prev = 0i64;
        for c in values {
            match *c {
                Code::Num(v) => {
                    let s = (v * p).round() as i64;
                    put_uvar(out, zigzag(s - prev) << 1);
                    prev = s;
                }
                Code::Text(i) => put_uvar(out, (u64::from(i) << 1) | 1),
            }
        }
        return;
    }
    out.push(MODE_GORILLA);
    let mut w = Bits::default();
    let mut prev = 0u64;
    let (mut lead, mut trail) = (u32::MAX, 0u32);
    for (i, c) in values.iter().enumerate() {
        let v = to_bits(*c);
        if i == 0 {
            w.put(v, 64);
            prev = v;
            continue;
        }
        let x = v ^ prev;
        prev = v;
        if x == 0 {
            w.put(0, 1);
            continue;
        }
        w.put(1, 1);
        let l = x.leading_zeros().min(31);
        let t = x.trailing_zeros();
        if lead != u32::MAX && l >= lead && t >= trail {
            w.put(0, 1);
            w.put(x >> trail, 64 - lead - trail);
        } else {
            w.put(1, 1);
            w.put(u64::from(l), 5);
            let len = 64 - l - t;
            w.put(u64::from(len - 1), 6);
            w.put(x >> t, len);
            (lead, trail) = (l, t);
        }
    }
    put_bytes(out, &w.finish());
}

pub fn read_values(r: &mut Reader<'_>, n: usize) -> Option<Vec<Code>> {
    let mut out = Vec::with_capacity(n.min(1 << 20));
    match r.u8()? {
        MODE_DECIMAL => {
            let p = *POW10.get(usize::from(r.u8()?))?;
            let mut prev = 0i64;
            for _ in 0..n {
                let v = r.uvar()?;
                if v & 1 == 1 {
                    out.push(Code::Text(u32::try_from(v >> 1).ok()?));
                } else {
                    prev = prev.checked_add(unzigzag(v >> 1))?;
                    out.push(Code::Num(prev as f64 / p));
                }
            }
        }
        MODE_GORILLA => {
            let mut b = BitReader::new(r.bytes()?);
            let mut prev = 0u64;
            let (mut lead, mut trail) = (0u32, 0u32);
            for i in 0..n {
                let v = if i == 0 {
                    b.get(64)?
                } else if b.get(1)? == 0 {
                    prev
                } else {
                    if b.get(1)? == 1 {
                        lead = u32::try_from(b.get(5)?).ok()?;
                        let len = u32::try_from(b.get(6)?).ok()? + 1;
                        trail = 64u32.checked_sub(lead + len)?;
                    }
                    let len = 64u32.checked_sub(lead + trail)?;
                    prev ^ (b.get(len)? << trail)
                };
                prev = v;
                out.push(from_bits(v));
            }
        }
        _ => return None,
    }
    Some(out)
}

#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    cur: u64,
    n: u32,
}

impl Bits {
    /// The low `len` bits of `v`, most significant first.
    fn put(&mut self, v: u64, len: u32) {
        for i in (0..len).rev() {
            self.cur = (self.cur << 1) | ((v >> i) & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.cur as u8);
                self.cur = 0;
                self.n = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push((self.cur << (8 - self.n)) as u8);
        }
        self.out
    }
}

struct BitReader<'a> {
    b: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, bit: 0 }
    }

    fn get(&mut self, len: u32) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..len {
            let byte = *self.b.get(self.bit / 8)?;
            v = (v << 1) | u64::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(v)
    }
}

/// CRC-32 (IEEE), as zlib computes it.
pub fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        t
    });
    let mut c = !0u32;
    for &b in data {
        c = t[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(values: &[Code]) -> usize {
        let mut out = Vec::new();
        put_values(&mut out, values);
        let back = read_values(&mut Reader::new(&out), values.len()).unwrap();
        assert_eq!(back.len(), values.len());
        for (a, b) in values.iter().zip(&back) {
            match (a, b) {
                (Code::Num(x), Code::Num(y)) => {
                    assert!(x.to_bits() == y.to_bits() || x == y, "{x} {y}")
                }
                _ => assert_eq!(a, b),
            }
        }
        out.len()
    }

    #[test]
    fn values_roundtrip_in_both_modes() {
        let temps: Vec<Code> = (0..1000)
            .map(|i| Code::Num(21.0 + f64::from(i % 37) / 100.0))
            .collect();
        let n = roundtrip(&temps);
        assert!(n < 1100, "two decimals: about a byte each, got {n}");
        let mixed = vec![
            Code::Num(1.5),
            Code::Text(0),
            Code::Num(1.75),
            Code::Text(1),
            Code::Num(-3.0),
        ];
        roundtrip(&mixed);
        let noisy: Vec<Code> = (0..500)
            .map(|i| Code::Num((f64::from(i) * 0.731).sin() * 1e-7 + 1.0 / 3.0))
            .collect();
        roundtrip(&noisy);
        roundtrip(&[Code::Num(f64::NAN), Code::Num(f64::INFINITY), Code::Text(7)]);
        roundtrip(&[Code::Num(1e300), Code::Num(-0.0), Code::Num(5e-324)]);
        roundtrip(&[]);
    }

    #[test]
    fn times_and_blocks() {
        let ts: Vec<i64> = (0..100)
            .map(|i| 1_766_000_000_000 + i * 10_000 + (i % 3) * 7)
            .collect();
        let mut out = Vec::new();
        put_times(&mut out, &ts);
        assert!(out.len() < 220, "{}", out.len());
        assert_eq!(read_times(&mut Reader::new(&out), ts.len()).unwrap(), ts);

        let mut file = block(Kind::Samples, false, 3, 1, 2, b"hello");
        file.extend(block(Kind::Attrs, true, MULTI, 3, 4, b"world"));
        let good = file.len();
        file.extend(&block(Kind::Stats, false, 1, 5, 6, b"torn")[..20]);
        let (bl, len) = blocks(&file);
        assert_eq!(len, good);
        assert_eq!(bl.len(), 2);
        assert_eq!(
            (bl[1].1.kind, bl[1].1.sealed, bl[1].1.series),
            (Kind::Attrs, true, MULTI)
        );
        // A flipped byte in a payload fails the CRC.
        file[HEADER + 1] ^= 1;
        assert!(blocks(&file).0.is_empty());
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
