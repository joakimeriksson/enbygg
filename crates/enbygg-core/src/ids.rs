//! Random identifiers: ULIDs for contexts, hex ids for registries and tokens.

use crate::time::Timestamp;

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Fill `buf` from the OS random source.
///
/// # Panics
/// If the OS has no working random source. Nothing secure can run without one, so this is the one
/// place the core panics on its environment rather than on input.
pub fn fill_random(buf: &mut [u8]) {
    #[allow(clippy::expect_used)]
    getrandom::fill(buf).expect("the OS random source failed");
}

pub fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    fill_random(&mut b);
    u64::from_le_bytes(b)
}

/// A uniformly distributed float in `[0, 1)`.
pub fn random_f64() -> f64 {
    (random_u64() >> 11) as f64 / (1u64 << 53) as f64
}

/// `bytes` random bytes as lowercase hex (HA's `uuid4().hex` is `random_hex(16)`).
pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    fill_random(&mut b);
    hex(&b)
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0xf) as usize] as char);
    }
    s
}

/// A ULID (48-bit millisecond timestamp + 80 random bits, Crockford base32), as HA's `ulid_now()`.
pub fn ulid() -> String {
    let ms = Timestamp::now().as_millis().max(0) as u128 & ((1 << 48) - 1);
    let mut r = [0u8; 16];
    fill_random(&mut r[6..]);
    let v = (ms << 80) | u128::from_be_bytes(r);
    (0..26)
        .map(|i| CROCKFORD[((v >> ((25 - i) * 5)) & 31) as usize] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulid_shape() {
        let a = ulid();
        let b = ulid();
        assert_eq!(a.len(), 26);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| CROCKFORD.contains(&c)));
    }

    #[test]
    fn hex_ids() {
        assert_eq!(random_hex(16).len(), 32);
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");
    }

    #[test]
    fn random_float_range() {
        for _ in 0..1000 {
            let f = random_f64();
            assert!((0.0..1.0).contains(&f));
        }
    }
}
