//! IEC 61131-3 elementary data types and run-time values.

use std::fmt;
use std::sync::Arc;

/// An elementary data type (IEC 61131-3 §6.4.2). Integers of every width share one run-time
/// representation (`i64`) and are wrapped to their width when stored. `TIME` and `TIME_OF_DAY`
/// are microseconds; `TOD` counts from midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Bool,
    SInt,
    Int,
    DInt,
    LInt,
    USInt,
    UInt,
    UDInt,
    ULInt,
    Byte,
    Word,
    DWord,
    LWord,
    Real,
    LReal,
    Time,
    Tod,
    String,
}

impl Ty {
    pub fn parse(name: &str) -> Option<Ty> {
        Some(match name.to_ascii_uppercase().as_str() {
            "BOOL" => Ty::Bool,
            "SINT" => Ty::SInt,
            "INT" => Ty::Int,
            "DINT" => Ty::DInt,
            "LINT" => Ty::LInt,
            "USINT" => Ty::USInt,
            "UINT" => Ty::UInt,
            "UDINT" => Ty::UDInt,
            "ULINT" => Ty::ULInt,
            "BYTE" => Ty::Byte,
            "WORD" => Ty::Word,
            "DWORD" => Ty::DWord,
            "LWORD" => Ty::LWord,
            "REAL" => Ty::Real,
            "LREAL" => Ty::LReal,
            "TIME" | "LTIME" => Ty::Time,
            "TIME_OF_DAY" | "TOD" | "LTIME_OF_DAY" | "LTOD" => Ty::Tod,
            "STRING" | "WSTRING" => Ty::String,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Ty::Bool => "BOOL",
            Ty::SInt => "SINT",
            Ty::Int => "INT",
            Ty::DInt => "DINT",
            Ty::LInt => "LINT",
            Ty::USInt => "USINT",
            Ty::UInt => "UINT",
            Ty::UDInt => "UDINT",
            Ty::ULInt => "ULINT",
            Ty::Byte => "BYTE",
            Ty::Word => "WORD",
            Ty::DWord => "DWORD",
            Ty::LWord => "LWORD",
            Ty::Real => "REAL",
            Ty::LReal => "LREAL",
            Ty::Time => "TIME",
            Ty::Tod => "TIME_OF_DAY",
            Ty::String => "STRING",
        }
    }

    pub fn is_int(self) -> bool {
        self.int_range().is_some()
    }

    /// Bit strings (`BYTE`..`LWORD`): integers that also allow bitwise `AND`/`OR`/`XOR`/`NOT`.
    pub fn is_bits(self) -> bool {
        matches!(self, Ty::Byte | Ty::Word | Ty::DWord | Ty::LWord)
    }

    pub fn is_real(self) -> bool {
        matches!(self, Ty::Real | Ty::LReal)
    }

    pub fn is_num(self) -> bool {
        self.is_int() || self.is_real()
    }

    /// Width in bits and signedness of an integer type.
    fn int_range(self) -> Option<(u32, bool)> {
        Some(match self {
            Ty::SInt => (8, true),
            Ty::Int => (16, true),
            Ty::DInt => (32, true),
            Ty::LInt => (64, true),
            Ty::USInt | Ty::Byte => (8, false),
            Ty::UInt | Ty::Word => (16, false),
            Ty::UDInt | Ty::DWord => (32, false),
            Ty::ULInt | Ty::LWord => (64, false),
            _ => return None,
        })
    }

    /// Rank for implicit widening: an `INT` widens to `DINT`, `LINT`, `REAL` or `LREAL`
    /// (IEC 61131-3 §6.4.2, figure 11).
    fn rank(self) -> u8 {
        match self {
            Ty::SInt | Ty::USInt | Ty::Byte => 1,
            Ty::Int | Ty::UInt | Ty::Word => 2,
            Ty::DInt | Ty::UDInt | Ty::DWord => 3,
            Ty::LInt | Ty::ULInt | Ty::LWord => 4,
            Ty::Real => 5,
            Ty::LReal => 6,
            _ => 0,
        }
    }

    /// Whether a value of type `self` can be assigned to `target` without an explicit
    /// conversion. Follows the standard's implicit conversions, with integers of the same
    /// signedness widening, unsigned widening into a larger signed type, and integers up to
    /// `DINT` into `REAL`/`LREAL`.
    pub fn assignable_to(self, target: Ty) -> bool {
        if self == target {
            return true;
        }
        match (self.int_range(), target.int_range()) {
            (Some((w1, s1)), Some((w2, s2))) => {
                (s1 == s2 && w1 < w2)
                    || (!s1 && s2 && w1 < w2)
                    || (self.is_bits() && target.is_bits() && w1 < w2)
            }
            (Some((w, _)), None) if target.is_real() => w <= 32 && (target == Ty::LReal || w <= 16),
            _ => self == Ty::Real && target == Ty::LReal,
        }
    }

    /// The common type of two numeric operands, if one widens into the other.
    pub fn common(a: Ty, b: Ty) -> Option<Ty> {
        if a == b {
            Some(a)
        } else if a.assignable_to(b) {
            Some(b)
        } else if b.assignable_to(a) {
            Some(a)
        } else if a.is_num() && b.is_num() {
            // e.g. DINT and REAL: both widen to LREAL.
            let wide = if a.rank().max(b.rank()) >= 5 || a.is_real() || b.is_real() {
                Ty::LReal
            } else {
                Ty::LInt
            };
            (a.assignable_to(wide) && b.assignable_to(wide)).then_some(wide)
        } else {
            None
        }
    }

    /// The default initial value (IEC 61131-3 §6.4.2, table 10).
    pub fn default_value(self) -> Value {
        match self {
            Ty::Bool => Value::Bool(false),
            Ty::Real | Ty::LReal => Value::Real(0.0),
            Ty::Time | Ty::Tod => Value::Time(0),
            Ty::String => Value::Str(Arc::from("")),
            _ => Value::Int(0),
        }
    }

    /// Bring a value into this type's range: integers wrap to their width (an
    /// implementation-dependent choice the standard allows for overflow), `REAL` rounds to
    /// 32-bit precision, `TOD` wraps at midnight.
    pub fn normalize(self, v: Value) -> Value {
        match (self, v) {
            (Ty::Bool, Value::Bool(b)) => Value::Bool(b),
            (t, Value::Int(i)) if t.is_int() => Value::Int(t.wrap(i)),
            (t, Value::Real(r)) if t.is_int() => Value::Int(t.wrap(round_half_away(r))),
            (Ty::Real, Value::Real(r)) => Value::Real(f64::from(r as f32)),
            (Ty::Real, Value::Int(i)) => Value::Real(f64::from(i as f32)),
            (Ty::LReal, Value::Real(r)) => Value::Real(r),
            (Ty::LReal, Value::Int(i)) => Value::Real(i as f64),
            (Ty::Time, Value::Time(t)) => Value::Time(t),
            (Ty::Time | Ty::Tod, Value::Int(t)) => self.normalize(Value::Time(t)),
            (Ty::Tod, Value::Time(t)) => Value::Time(t.rem_euclid(DAY_US)),
            (Ty::String, Value::Str(s)) => Value::Str(s),
            (t, _) => t.default_value(),
        }
    }

    fn wrap(self, i: i64) -> i64 {
        match self.int_range() {
            Some((64, _)) | None => i,
            Some((w, true)) => {
                let shift = 64 - w;
                (i << shift) >> shift
            }
            Some((w, false)) => i & ((1i64 << w) - 1),
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Microseconds in a day.
pub const DAY_US: i64 = 86_400_000_000;

/// IEC conversions from `REAL` to integer round to nearest, halves away from zero.
pub fn round_half_away(r: f64) -> i64 {
    if r.is_nan() { 0 } else { r.round() as i64 }
}

/// A run-time value. Cloning is cheap (strings are shared).
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Real(f64),
    /// `TIME` or `TIME_OF_DAY`, in microseconds.
    Time(i64),
    Str(Arc<str>),
}

impl Value {
    pub fn as_bool(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::Real(r) => *r != 0.0,
            Value::Time(t) => *t != 0,
            Value::Str(s) => !s.is_empty(),
        }
    }

    pub fn as_int(&self) -> i64 {
        match self {
            Value::Bool(b) => i64::from(*b),
            Value::Int(i) | Value::Time(i) => *i,
            Value::Real(r) => round_half_away(*r),
            Value::Str(s) => s.trim().parse().unwrap_or(0),
        }
    }

    pub fn as_real(&self) -> f64 {
        match self {
            Value::Bool(b) => f64::from(u8::from(*b)),
            Value::Int(i) | Value::Time(i) => *i as f64,
            Value::Real(r) => *r,
            Value::Str(s) => s.trim().parse().unwrap_or(0.0),
        }
    }

    pub fn as_str(&self) -> Arc<str> {
        match self {
            Value::Str(s) => s.clone(),
            other => Arc::from(other.to_string()),
        }
    }

    /// JSON for monitoring and service data.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Bool(b) => (*b).into(),
            Value::Int(i) | Value::Time(i) => (*i).into(),
            Value::Real(r) => serde_json::Number::from_f64(*r)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Value::Str(s) => s.as_ref().into(),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Bool(b) => f.write_str(if *b { "TRUE" } else { "FALSE" }),
            Value::Int(i) => write!(f, "{i}"),
            Value::Real(r) => write!(f, "{r}"),
            Value::Time(t) => write!(f, "{}", format_time(*t)),
            Value::Str(s) => write!(f, "{s}"),
        }
    }
}

/// Format microseconds as an IEC duration literal, e.g. `T#1m30s`.
pub fn format_time(us: i64) -> String {
    if us == 0 {
        return "T#0s".into();
    }
    let mut out = String::from(if us < 0 { "T#-" } else { "T#" });
    let mut rest = us.unsigned_abs();
    for (unit, size) in [
        ("d", 86_400_000_000u64),
        ("h", 3_600_000_000),
        ("m", 60_000_000),
        ("s", 1_000_000),
        ("ms", 1_000),
        ("us", 1),
    ] {
        if rest >= size {
            out.push_str(&format!("{}{unit}", rest / size));
            rest %= size;
        }
    }
    out
}

/// Format microseconds since midnight as `TOD#hh:mm:ss`.
pub fn format_tod(us: i64) -> String {
    let s = us.rem_euclid(DAY_US) / 1_000_000;
    format!("TOD#{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_wrap_to_width() {
        assert_eq!(Ty::Int.normalize(Value::Int(32_768)), Value::Int(-32_768));
        assert_eq!(Ty::USInt.normalize(Value::Int(256)), Value::Int(0));
        assert_eq!(Ty::SInt.normalize(Value::Int(-129)), Value::Int(127));
        assert_eq!(Ty::Int.normalize(Value::Real(2.5)), Value::Int(3));
        assert_eq!(Ty::Int.normalize(Value::Real(-2.5)), Value::Int(-3));
    }

    #[test]
    fn implicit_widening() {
        assert!(Ty::Int.assignable_to(Ty::DInt));
        assert!(Ty::Int.assignable_to(Ty::Real));
        assert!(Ty::DInt.assignable_to(Ty::LReal));
        assert!(!Ty::DInt.assignable_to(Ty::Real));
        assert!(!Ty::DInt.assignable_to(Ty::Int));
        assert!(!Ty::Real.assignable_to(Ty::Int));
        assert!(Ty::UInt.assignable_to(Ty::DInt));
        assert!(!Ty::Int.assignable_to(Ty::UDInt));
        assert_eq!(Ty::common(Ty::Int, Ty::Real), Some(Ty::Real));
        assert_eq!(Ty::common(Ty::DInt, Ty::Real), Some(Ty::LReal));
        assert_eq!(Ty::common(Ty::Bool, Ty::Int), None);
    }

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(90_000_000), "T#1m30s");
        assert_eq!(format_time(1_500), "T#1ms500us");
        assert_eq!(
            format_tod(7 * 3_600_000_000 + 5 * 60_000_000),
            "TOD#07:05:00"
        );
        assert_eq!(Ty::Tod.normalize(Value::Time(DAY_US + 1)), Value::Time(1));
    }
}
