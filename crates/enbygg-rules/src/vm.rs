//! The bytecode VM: runs one scan of a program instance, including the standard function
//! blocks with the timing behaviour of IEC 61131-3 §6.6.3.5.
//!
//! Timers read the time at the start of the task cycle (`now`), so every timer in a scan sees
//! the same time and a scan is deterministic.

use std::sync::Arc;

use crate::ast::BinOp;
use crate::code::*;
use crate::value::{DAY_US, Ty, Value, format_time, format_tod, round_half_away};

/// The wall clock at the start of the cycle, in the configured time zone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WallClock {
    /// Microseconds since local midnight.
    pub tod: i64,
    /// ISO weekday: 1 = Monday .. 7 = Sunday.
    pub weekday: u8,
}

/// A service call requested by a program (`CALL_SERVICE`, `NOTIFY`) or by an output binding.
#[derive(Clone, Debug, PartialEq)]
pub struct ServiceRequest {
    pub domain: String,
    pub service: String,
    pub entity_id: Option<String>,
    pub data: serde_json::Map<String, serde_json::Value>,
}

/// A run-time error: the program instance stops, as a PLC does on an exception.
#[derive(Clone, Debug, PartialEq)]
pub struct Fault {
    pub line: u32,
    pub message: String,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Instructions one scan may execute before the watchdog stops the program.
pub const DEFAULT_BUDGET: u64 = 5_000_000;

/// Per-scan inputs and outputs.
pub struct ScanEnv<'a> {
    /// Monotonic time at the start of the cycle, µs.
    pub now: i64,
    pub clock: WallClock,
    pub requests: &'a mut Vec<ServiceRequest>,
    pub budget: u64,
    /// Earliest time a running timer falls due, if any.
    pub wake: Option<i64>,
}

/// Reusable scratch space for scans.
#[derive(Default)]
pub struct Machine {
    stack: Vec<Value>,
    frames: Vec<(usize, u32, usize)>,
}

/// Run one scan of `code` over its instance slots and the unit's globals.
pub fn scan(
    code: &ProgramCode,
    slots: &mut [Value],
    globals: &mut [Value],
    env: &mut ScanEnv,
    m: &mut Machine,
) -> Result<(), Fault> {
    m.stack.clear();
    m.frames.clear();
    let mut pc: usize = 0;
    let mut base: u32 = 0;
    let mut budget = env.budget;
    loop {
        let Some(op) = code.code.get(pc) else {
            return Err(fault(code, pc, "internal: ran past the end of the code"));
        };
        pc += 1;
        budget = match budget.checked_sub(1) {
            Some(b) => b,
            None => {
                return Err(fault(
                    code,
                    pc,
                    "watchdog: the scan did not finish (an endless loop?)",
                ));
            }
        };
        match op {
            Op::Const(i) => {
                let v = code
                    .consts
                    .get(*i as usize)
                    .cloned()
                    .unwrap_or(Value::Int(0));
                m.stack.push(v);
            }
            Op::Load(a) => {
                let v =
                    read(slots, globals, base, *a).ok_or_else(|| fault(code, pc, "bad slot"))?;
                m.stack.push(v);
            }
            Op::Store(a, ty) => {
                let v = pop(&mut m.stack, code, pc)?;
                write(slots, globals, base, *a, ty.normalize(v))
                    .ok_or_else(|| fault(code, pc, "bad slot"))?;
            }
            Op::LoadIdx { base: a, lo, len } => {
                let idx = pop(&mut m.stack, code, pc)?.as_int();
                let off = index(idx, *lo, *len).ok_or_else(|| {
                    fault(
                        code,
                        pc,
                        &format!("index {idx} is outside {lo}..{}", lo + *len as i64 - 1),
                    )
                })?;
                let v = read(slots, globals, base, offset(*a, off))
                    .ok_or_else(|| fault(code, pc, "bad slot"))?;
                m.stack.push(v);
            }
            Op::StoreIdx {
                base: a,
                lo,
                len,
                ty,
            } => {
                let v = pop(&mut m.stack, code, pc)?;
                let idx = pop(&mut m.stack, code, pc)?.as_int();
                let off = index(idx, *lo, *len).ok_or_else(|| {
                    fault(
                        code,
                        pc,
                        &format!("index {idx} is outside {lo}..{}", lo + *len as i64 - 1),
                    )
                })?;
                write(slots, globals, base, offset(*a, off), ty.normalize(v))
                    .ok_or_else(|| fault(code, pc, "bad slot"))?;
            }
            Op::Neg => {
                let v = pop(&mut m.stack, code, pc)?;
                m.stack.push(match v {
                    Value::Int(i) => Value::Int(i.wrapping_neg()),
                    Value::Real(r) => Value::Real(-r),
                    Value::Time(t) => Value::Time(-t),
                    other => other,
                });
            }
            Op::Not => {
                let v = pop(&mut m.stack, code, pc)?;
                m.stack.push(Value::Bool(!v.as_bool()));
            }
            Op::BitNot(ty) => {
                let v = pop(&mut m.stack, code, pc)?;
                m.stack.push(ty.normalize(Value::Int(!v.as_int())));
            }
            Op::Bin(op) => {
                let b = pop(&mut m.stack, code, pc)?;
                let a = pop(&mut m.stack, code, pc)?;
                let v = binop(*op, &a, &b).map_err(|e| fault(code, pc, &e))?;
                m.stack.push(v);
            }
            Op::Jmp(t) => pc = *t as usize,
            Op::Jz(t) => {
                if !pop(&mut m.stack, code, pc)?.as_bool() {
                    pc = *t as usize;
                }
            }
            Op::Pop => {
                pop(&mut m.stack, code, pc)?;
            }
            Op::Pick(n) => {
                let len = m.stack.len();
                let v = len
                    .checked_sub(1 + *n as usize)
                    .and_then(|i| m.stack.get(i))
                    .cloned()
                    .ok_or_else(|| fault(code, pc, "internal: stack underflow"))?;
                m.stack.push(v);
            }
            Op::CallFn(f, argc) => {
                let n = *argc as usize;
                if m.stack.len() < n {
                    return Err(fault(code, pc, "internal: stack underflow"));
                }
                let args = m.stack.split_off(m.stack.len() - n);
                let v = call_fn(*f, &args, env).map_err(|e| fault(code, pc, &e))?;
                m.stack.push(v);
            }
            Op::CallStdFb(fb, rel) => {
                let start = (base + rel) as usize;
                let end = start + fb.fields().len();
                let Some(inst) = slots.get_mut(start..end) else {
                    return Err(fault(code, pc, "bad slot"));
                };
                run_std_fb(*fb, inst, env.now, &mut env.wake);
            }
            Op::CallFb(i, rel) => {
                let Some(entry) = code.fb_entry.get(*i as usize) else {
                    return Err(fault(code, pc, "internal: unknown function block"));
                };
                m.frames.push((pc, base, m.stack.len()));
                base += rel;
                pc = *entry as usize;
            }
            Op::CallUserFn(i) => {
                let Some(region) = code.functions.get(*i as usize) else {
                    return Err(fault(code, pc, "internal: unknown function"));
                };
                for s in &region.reset {
                    let s = *s as usize;
                    if let (Some(slot), Some(info)) = (slots.get_mut(s), code.slots.get(s)) {
                        *slot = info.init.clone();
                    }
                }
                m.frames.push((pc, base, m.stack.len()));
                base = region.base;
                pc = region.entry as usize;
            }
            Op::Ret => match m.frames.pop() {
                Some((ret, b, depth)) => {
                    pc = ret;
                    base = b;
                    m.stack.truncate(depth);
                }
                None => {
                    env.budget = budget;
                    return Ok(());
                }
            },
        }
    }
}

fn fault(code: &ProgramCode, pc: usize, message: &str) -> Fault {
    Fault {
        line: code.lines.get(pc.saturating_sub(1)).copied().unwrap_or(0),
        message: message.to_string(),
    }
}

fn pop(stack: &mut Vec<Value>, code: &ProgramCode, pc: usize) -> Result<Value, Fault> {
    stack
        .pop()
        .ok_or_else(|| fault(code, pc, "internal: stack underflow"))
}

fn index(idx: i64, lo: i64, len: u32) -> Option<u32> {
    let off = idx.checked_sub(lo)?;
    (0..len as i64).contains(&off).then_some(off as u32)
}

fn offset(a: Addr, off: u32) -> Addr {
    match a {
        Addr::Rel(b) => Addr::Rel(b + off),
        Addr::Abs(b) => Addr::Abs(b + off),
        Addr::Glob(b) => Addr::Glob(b + off),
    }
}

fn read(slots: &[Value], globals: &[Value], base: u32, a: Addr) -> Option<Value> {
    match a {
        Addr::Rel(o) => slots.get((base + o) as usize).cloned(),
        Addr::Abs(o) => slots.get(o as usize).cloned(),
        Addr::Glob(o) => globals.get(o as usize).cloned(),
    }
}

fn write(slots: &mut [Value], globals: &mut [Value], base: u32, a: Addr, v: Value) -> Option<()> {
    let slot = match a {
        Addr::Rel(o) => slots.get_mut((base + o) as usize)?,
        Addr::Abs(o) => slots.get_mut(o as usize)?,
        Addr::Glob(o) => globals.get_mut(o as usize)?,
    };
    *slot = v;
    Some(())
}

// --- operators ---

fn cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    use Value::*;
    match (a, b) {
        (Int(x), Int(y)) | (Time(x), Time(y)) => Some(x.cmp(y)),
        (Bool(x), Bool(y)) => Some(x.cmp(y)),
        (Str(x), Str(y)) => Some(x.cmp(y)),
        (Int(_) | Real(_), Int(_) | Real(_)) => a.as_real().partial_cmp(&b.as_real()),
        _ => None,
    }
}

/// Apply a binary operator. Integers wrap at 64 bits (stores wrap them to their width).
pub fn binop(op: BinOp, a: &Value, b: &Value) -> Result<Value, String> {
    use Value::*;
    let real = matches!(a, Real(_)) || matches!(b, Real(_));
    Ok(match op {
        BinOp::And | BinOp::Or | BinOp::Xor => match (a, b) {
            (Bool(x), Bool(y)) => Bool(match op {
                BinOp::And => *x && *y,
                BinOp::Or => *x || *y,
                _ => x ^ y,
            }),
            _ => {
                let (x, y) = (a.as_int(), b.as_int());
                Int(match op {
                    BinOp::And => x & y,
                    BinOp::Or => x | y,
                    _ => x ^ y,
                })
            }
        },
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            let Some(o) = cmp(a, b) else {
                return Err(format!("cannot compare {a} and {b}"));
            };
            use std::cmp::Ordering::*;
            Bool(match op {
                BinOp::Eq => o == Equal,
                BinOp::Ne => o != Equal,
                BinOp::Lt => o == Less,
                BinOp::Le => o != Greater,
                BinOp::Gt => o == Greater,
                _ => o != Less,
            })
        }
        BinOp::Add => match (a, b) {
            (Time(x), Time(y)) => Time(x.wrapping_add(*y)),
            _ if real => Real(a.as_real() + b.as_real()),
            _ => Int(a.as_int().wrapping_add(b.as_int())),
        },
        BinOp::Sub => match (a, b) {
            (Time(x), Time(y)) => Time(x.wrapping_sub(*y)),
            _ if real => Real(a.as_real() - b.as_real()),
            _ => Int(a.as_int().wrapping_sub(b.as_int())),
        },
        BinOp::Mul => match (a, b) {
            (Time(t), Int(i)) | (Int(i), Time(t)) => Time(t.wrapping_mul(*i)),
            (Time(t), Real(r)) | (Real(r), Time(t)) => Time((*t as f64 * r).round() as i64),
            _ if real => Real(a.as_real() * b.as_real()),
            _ => Int(a.as_int().wrapping_mul(b.as_int())),
        },
        BinOp::Div => match (a, b) {
            (_, Int(0)) => return Err("division by zero".into()),
            (_, Real(r)) if *r == 0.0 => return Err("division by zero".into()),
            (Time(t), Int(i)) => Time(t / i),
            (Time(t), Real(r)) => Time((*t as f64 / r).round() as i64),
            _ if real => Real(a.as_real() / b.as_real()),
            // Integer division truncates toward zero.
            _ => Int(a.as_int().wrapping_div(b.as_int())),
        },
        // IEC 61131-3: IN1 MOD 0 = 0.
        BinOp::Mod => match b.as_int() {
            0 => Int(0),
            y => Int(a.as_int().wrapping_rem(y)),
        },
        BinOp::Pow => Real(a.as_real().powf(b.as_real())),
    })
}

// --- standard function blocks ---

fn b(v: &Value) -> bool {
    v.as_bool()
}

fn t(v: &Value) -> i64 {
    match v {
        Value::Time(t) => *t,
        other => other.as_int(),
    }
}

fn set_wake(wake: &mut Option<i64>, at: i64) {
    *wake = Some(wake.map_or(at, |w| w.min(at)));
}

/// INT range for counters.
const PV_MAX: i64 = i16::MAX as i64;
const PV_MIN: i64 = i16::MIN as i64;

/// Execute one call of a standard function block over its instance slots (in the field order
/// of [`StdFb::fields`]).
pub fn run_std_fb(fb: StdFb, s: &mut [Value], now: i64, wake: &mut Option<i64>) {
    use Value::{Bool, Int, Time};
    match fb {
        // IN, PT, Q, ET, _START, _RUN, _PREV
        StdFb::Ton => {
            let (input, pt) = (b(&s[0]), t(&s[1]).max(0));
            if !input {
                s[2] = Bool(false);
                s[3] = Time(0);
                s[5] = Bool(false);
            } else {
                if !b(&s[5]) {
                    s[5] = Bool(true);
                    s[4] = Time(now);
                }
                let start = t(&s[4]);
                let et = (now - start).clamp(0, pt);
                s[3] = Time(et);
                s[2] = Bool(et >= pt);
                if et < pt {
                    set_wake(wake, start + pt);
                }
            }
            s[6] = Bool(input);
        }
        StdFb::Tof => {
            let (input, pt) = (b(&s[0]), t(&s[1]).max(0));
            if input {
                s[2] = Bool(true);
                s[3] = Time(0);
                s[5] = Bool(false);
            } else {
                if b(&s[6]) {
                    // Falling edge of IN: start the off delay.
                    s[5] = Bool(true);
                    s[4] = Time(now);
                }
                if b(&s[5]) {
                    let start = t(&s[4]);
                    let et = (now - start).clamp(0, pt);
                    s[3] = Time(et);
                    if et >= pt {
                        s[2] = Bool(false);
                        s[5] = Bool(false);
                    } else {
                        set_wake(wake, start + pt);
                    }
                }
            }
            s[6] = Bool(input);
        }
        StdFb::Tp => {
            let (input, pt) = (b(&s[0]), t(&s[1]).max(0));
            if b(&s[5]) {
                let start = t(&s[4]);
                let et = (now - start).clamp(0, pt);
                s[3] = Time(et);
                if et >= pt {
                    s[2] = Bool(false);
                    s[5] = Bool(false);
                } else {
                    set_wake(wake, start + pt);
                }
            }
            if !b(&s[5]) {
                if input && !b(&s[6]) {
                    // Rising edge while no pulse is running: start a pulse (not retriggerable).
                    s[4] = Time(now);
                    s[3] = Time(0);
                    if pt > 0 {
                        s[2] = Bool(true);
                        s[5] = Bool(true);
                        set_wake(wake, now + pt);
                    } else {
                        s[2] = Bool(false);
                    }
                } else if !input {
                    s[3] = Time(0);
                }
            }
            s[6] = Bool(input);
        }
        // CLK, Q, _M, _INIT
        StdFb::RTrig => {
            let clk = b(&s[0]);
            s[1] = Bool(clk && !b(&s[2]));
            s[2] = Bool(clk);
        }
        StdFb::FTrig => {
            // The standard's definition: Q := NOT CLK AND NOT M; M := NOT CLK. With M
            // initially FALSE, the first call with CLK = FALSE gives Q = TRUE.
            let clk = b(&s[0]);
            s[1] = Bool(!clk && !b(&s[2]));
            s[2] = Bool(!clk);
        }
        StdFb::Rising | StdFb::Falling => {
            let clk = b(&s[0]);
            if !b(&s[3]) {
                s[3] = Bool(true);
                s[1] = Bool(false);
            } else {
                let prev = b(&s[2]);
                s[1] = Bool(if fb == StdFb::Rising {
                    clk && !prev
                } else {
                    !clk && prev
                });
            }
            s[2] = Bool(clk);
        }
        // S1, R, Q1: set dominant.
        StdFb::Sr => {
            let q = b(&s[0]) || (!b(&s[1]) && b(&s[2]));
            s[2] = Bool(q);
        }
        // S, R1, Q1: reset dominant.
        StdFb::Rs => {
            let q = !b(&s[1]) && (b(&s[0]) || b(&s[2]));
            s[2] = Bool(q);
        }
        // CU, R, PV, Q, CV, _MU
        StdFb::Ctu => {
            let cu = b(&s[0]);
            let edge = cu && !b(&s[5]);
            s[5] = Bool(cu);
            let mut cv = s[4].as_int();
            if b(&s[1]) {
                cv = 0;
            } else if edge && cv < PV_MAX {
                cv += 1;
            }
            s[4] = Int(cv);
            s[3] = Bool(cv >= s[2].as_int());
        }
        // CD, LD, PV, Q, CV, _MD
        StdFb::Ctd => {
            let cd = b(&s[0]);
            let edge = cd && !b(&s[5]);
            s[5] = Bool(cd);
            let mut cv = s[4].as_int();
            if b(&s[1]) {
                cv = s[2].as_int();
            } else if edge && cv > PV_MIN {
                cv -= 1;
            }
            s[4] = Int(cv);
            s[3] = Bool(cv <= 0);
        }
        // CU, CD, R, LD, PV, QU, QD, CV, _MU, _MD
        StdFb::Ctud => {
            let (cu, cd) = (b(&s[0]), b(&s[1]));
            let up = cu && !b(&s[8]);
            let down = cd && !b(&s[9]);
            s[8] = Bool(cu);
            s[9] = Bool(cd);
            let pv = s[4].as_int();
            let mut cv = s[7].as_int();
            if b(&s[2]) {
                cv = 0;
            } else if b(&s[3]) {
                cv = pv;
            } else if !(up && down) {
                if up && cv < PV_MAX {
                    cv += 1;
                } else if down && cv > PV_MIN {
                    cv -= 1;
                }
            }
            s[7] = Int(cv);
            s[5] = Bool(cv >= pv);
            s[6] = Bool(cv <= 0);
        }
    }
}

// --- standard functions ---

fn arg(args: &[Value], i: usize) -> &Value {
    static ZERO: Value = Value::Int(0);
    args.get(i).unwrap_or(&ZERO)
}

fn chars(v: &Value) -> Vec<char> {
    v.as_str().chars().collect()
}

fn string(cs: &[char]) -> Value {
    Value::Str(Arc::from(cs.iter().collect::<String>()))
}

/// Clamp a 1-based IEC string position/length into range.
fn clamp(i: i64, max: usize) -> usize {
    i.clamp(0, max as i64) as usize
}

fn call_fn(f: StdFn, args: &[Value], env: &mut ScanEnv) -> Result<Value, String> {
    use Value::*;
    let a0 = arg(args, 0);
    let math = |g: fn(f64) -> f64| Real(g(a0.as_real()));
    Ok(match f {
        StdFn::Abs => match a0 {
            Int(i) => Int(i.wrapping_abs()),
            v => Real(v.as_real().abs()),
        },
        StdFn::Sqrt => math(f64::sqrt),
        StdFn::Ln => math(f64::ln),
        StdFn::Log => math(f64::log10),
        StdFn::Exp => math(f64::exp),
        StdFn::Sin => math(f64::sin),
        StdFn::Cos => math(f64::cos),
        StdFn::Tan => math(f64::tan),
        StdFn::Asin => math(f64::asin),
        StdFn::Acos => math(f64::acos),
        StdFn::Atan => math(f64::atan),
        StdFn::Expt => Real(a0.as_real().powf(arg(args, 1).as_real())),
        StdFn::Trunc => Int(a0.as_real().trunc() as i64),
        StdFn::Max | StdFn::Min => {
            let mut best = a0.clone();
            for v in &args[1..] {
                let o = cmp(v, &best).ok_or("cannot compare these values")?;
                let better = if f == StdFn::Max {
                    o == std::cmp::Ordering::Greater
                } else {
                    o == std::cmp::Ordering::Less
                };
                if better {
                    best = v.clone();
                }
            }
            best
        }
        StdFn::Limit => {
            let (mn, v, mx) = (a0, arg(args, 1), arg(args, 2));
            if cmp(v, mn) == Some(std::cmp::Ordering::Less) {
                mn.clone()
            } else if cmp(v, mx) == Some(std::cmp::Ordering::Greater) {
                mx.clone()
            } else {
                v.clone()
            }
        }
        StdFn::Sel => {
            if a0.as_bool() {
                arg(args, 2).clone()
            } else {
                arg(args, 1).clone()
            }
        }
        StdFn::Mux => {
            let k = a0.as_int();
            if k < 0 || k as usize + 1 >= args.len() {
                return Err(format!("MUX: K = {k} selects no input"));
            }
            args[k as usize + 1].clone()
        }
        StdFn::Shl(ty) | StdFn::Shr(ty) | StdFn::Rol(ty) | StdFn::Ror(ty) => {
            let bits = match ty {
                Ty::SInt | Ty::USInt | Ty::Byte => 8,
                Ty::Int | Ty::UInt | Ty::Word => 16,
                Ty::DInt | Ty::UDInt | Ty::DWord => 32,
                _ => 64,
            };
            let mask: u64 = if bits == 64 {
                u64::MAX
            } else {
                (1u64 << bits) - 1
            };
            let x = (a0.as_int() as u64) & mask;
            let n = (arg(args, 1).as_int().max(0) as u32) % 64;
            let r = match f {
                StdFn::Shl(_) => x.checked_shl(n).unwrap_or(0),
                StdFn::Shr(_) => x.checked_shr(n).unwrap_or(0),
                StdFn::Rol(_) => {
                    let n = n % bits;
                    ((x << n) | (x >> ((bits - n) % bits))) & mask
                }
                _ => {
                    let n = n % bits;
                    ((x >> n) | (x << ((bits - n) % bits))) & mask
                }
            };
            ty.normalize(Int((r & mask) as i64))
        }
        StdFn::Len => Int(a0.as_str().chars().count() as i64),
        StdFn::Left => {
            let cs = chars(a0);
            let n = clamp(arg(args, 1).as_int(), cs.len());
            string(&cs[..n])
        }
        StdFn::Right => {
            let cs = chars(a0);
            let n = clamp(arg(args, 1).as_int(), cs.len());
            string(&cs[cs.len() - n..])
        }
        StdFn::Mid => {
            let cs = chars(a0);
            let p = clamp(arg(args, 2).as_int() - 1, cs.len());
            let n = clamp(arg(args, 1).as_int(), cs.len() - p);
            string(&cs[p..p + n])
        }
        StdFn::Concat => {
            let mut s = String::new();
            for v in args {
                s.push_str(&v.as_str());
            }
            Str(Arc::from(s))
        }
        StdFn::Insert => {
            let mut cs = chars(a0);
            let p = clamp(arg(args, 2).as_int(), cs.len());
            let ins = chars(arg(args, 1));
            cs.splice(p..p, ins);
            string(&cs)
        }
        StdFn::Delete => {
            let mut cs = chars(a0);
            let p = clamp(arg(args, 2).as_int() - 1, cs.len());
            let n = clamp(arg(args, 1).as_int(), cs.len() - p);
            cs.drain(p..p + n);
            string(&cs)
        }
        StdFn::Replace => {
            let mut cs = chars(a0);
            let p = clamp(arg(args, 3).as_int() - 1, cs.len());
            let n = clamp(arg(args, 2).as_int(), cs.len() - p);
            cs.splice(p..p + n, chars(arg(args, 1)));
            string(&cs)
        }
        StdFn::Find => {
            let hay = a0.as_str();
            let needle = arg(args, 1).as_str();
            match hay.find(needle.as_ref()) {
                Some(byte) if !needle.is_empty() => Int(hay[..byte].chars().count() as i64 + 1),
                _ => Int(0),
            }
        }
        StdFn::Conv(from, to) => convert(a0, from, to),
        StdFn::NowTod => Time(env.clock.tod),
        StdFn::Weekday => Int(i64::from(env.clock.weekday)),
        StdFn::CallService => {
            let service = a0.as_str();
            let Some((domain, svc)) = service.split_once('.') else {
                return Err(format!("CALL_SERVICE: `{service}` is not domain.service"));
            };
            let entity = arg(args, 1).as_str();
            let data = match args.get(2) {
                Some(d) if !d.as_str().trim().is_empty() => {
                    match serde_json::from_str::<serde_json::Value>(&d.as_str()) {
                        Ok(serde_json::Value::Object(m)) => m,
                        _ => return Err("CALL_SERVICE: data must be a JSON object".into()),
                    }
                }
                _ => serde_json::Map::new(),
            };
            env.requests.push(ServiceRequest {
                domain: domain.to_string(),
                service: svc.to_string(),
                entity_id: (!entity.is_empty()).then(|| entity.to_string()),
                data,
            });
            Bool(true)
        }
        StdFn::Notify => {
            let mut data = serde_json::Map::new();
            data.insert("message".into(), arg(args, 1).as_str().as_ref().into());
            env.requests.push(ServiceRequest {
                domain: "notify".into(),
                service: a0.as_str().to_string(),
                entity_id: None,
                data,
            });
            Bool(true)
        }
    })
}

/// `X_TO_Y`. Durations and times of day convert to and from integers in milliseconds, the
/// usual choice for this implementation-dependent mapping.
fn convert(v: &Value, from: Ty, to: Ty) -> Value {
    use Value::*;
    let as_ms = |us: i64| us / 1000;
    match to {
        Ty::Bool => Bool(match v {
            Str(s) => s.trim().eq_ignore_ascii_case("TRUE") || s.trim() == "1",
            other => other.as_bool(),
        }),
        Ty::String => Str(Arc::from(match (v, from) {
            (Time(t), Ty::Tod) => format_tod(*t),
            (Time(t), _) => format_time(*t),
            (Real(r), _) => format!("{r}"),
            (other, _) => other.to_string(),
        })),
        Ty::Time | Ty::Tod => {
            let us = match v {
                Time(t) => *t,
                Real(r) => (r * 1000.0).round() as i64,
                other => other.as_int().saturating_mul(1000),
            };
            to.normalize(Time(if to == Ty::Tod {
                us.rem_euclid(DAY_US)
            } else {
                us
            }))
        }
        t if t.is_real() => to.normalize(Real(match v {
            Time(us) => *us as f64 / 1000.0,
            other => other.as_real(),
        })),
        _ => to.normalize(Int(match v {
            Time(us) => as_ms(*us),
            Real(r) => round_half_away(*r),
            Str(s) => s
                .trim()
                .parse::<i64>()
                .unwrap_or_else(|_| s.trim().parse::<f64>().map(round_half_away).unwrap_or(0)),
            other => other.as_int(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timer(fb: StdFb) -> Vec<Value> {
        fb.fields().iter().map(|f| f.ty.default_value()).collect()
    }

    fn call(fb: StdFb, s: &mut [Value], input: bool, pt: i64, now: i64) -> (bool, i64) {
        s[0] = Value::Bool(input);
        s[1] = Value::Time(pt);
        let mut wake = None;
        run_std_fb(fb, s, now, &mut wake);
        (s[2].as_bool(), t(&s[3]))
    }

    const S: i64 = 1_000_000;

    #[test]
    fn ton_on_delay() {
        let mut s = timer(StdFb::Ton);
        assert_eq!(call(StdFb::Ton, &mut s, false, 5 * S, 0), (false, 0));
        assert_eq!(call(StdFb::Ton, &mut s, true, 5 * S, S), (false, 0));
        assert_eq!(call(StdFb::Ton, &mut s, true, 5 * S, 3 * S), (false, 2 * S));
        assert_eq!(call(StdFb::Ton, &mut s, true, 5 * S, 6 * S), (true, 5 * S));
        assert_eq!(call(StdFb::Ton, &mut s, true, 5 * S, 60 * S), (true, 5 * S));
        // IN off resets immediately.
        assert_eq!(call(StdFb::Ton, &mut s, false, 5 * S, 61 * S), (false, 0));
        // Interrupted before PT: no output.
        call(StdFb::Ton, &mut s, true, 5 * S, 70 * S);
        assert_eq!(call(StdFb::Ton, &mut s, false, 5 * S, 72 * S), (false, 0));
        assert_eq!(call(StdFb::Ton, &mut s, true, 5 * S, 73 * S), (false, 0));
        assert_eq!(call(StdFb::Ton, &mut s, true, 5 * S, 78 * S), (true, 5 * S));
    }

    #[test]
    fn tof_off_delay() {
        let mut s = timer(StdFb::Tof);
        assert_eq!(call(StdFb::Tof, &mut s, false, 5 * S, 0), (false, 0));
        assert_eq!(call(StdFb::Tof, &mut s, true, 5 * S, S), (true, 0));
        assert_eq!(call(StdFb::Tof, &mut s, false, 5 * S, 2 * S), (true, 0));
        assert_eq!(call(StdFb::Tof, &mut s, false, 5 * S, 4 * S), (true, 2 * S));
        // IN again during the delay: Q stays, ET resets.
        assert_eq!(call(StdFb::Tof, &mut s, true, 5 * S, 5 * S), (true, 0));
        call(StdFb::Tof, &mut s, false, 5 * S, 6 * S);
        assert_eq!(
            call(StdFb::Tof, &mut s, false, 5 * S, 11 * S),
            (false, 5 * S)
        );
        // ET stays at PT while IN is FALSE.
        assert_eq!(
            call(StdFb::Tof, &mut s, false, 5 * S, 20 * S),
            (false, 5 * S)
        );
    }

    #[test]
    fn tp_pulse_not_retriggerable() {
        let mut s = timer(StdFb::Tp);
        assert_eq!(call(StdFb::Tp, &mut s, true, 5 * S, 0), (true, 0));
        assert_eq!(call(StdFb::Tp, &mut s, false, 5 * S, 2 * S), (true, 2 * S));
        // A new rising edge during the pulse is ignored.
        assert_eq!(call(StdFb::Tp, &mut s, true, 5 * S, 3 * S), (true, 3 * S));
        assert_eq!(call(StdFb::Tp, &mut s, true, 5 * S, 5 * S), (false, 5 * S));
        // IN still TRUE after the pulse: ET holds PT, no new pulse.
        assert_eq!(call(StdFb::Tp, &mut s, true, 5 * S, 9 * S), (false, 5 * S));
        assert_eq!(call(StdFb::Tp, &mut s, false, 5 * S, 10 * S), (false, 0));
        assert_eq!(call(StdFb::Tp, &mut s, true, 5 * S, 11 * S), (true, 0));
    }

    #[test]
    fn timers_report_their_deadline() {
        let mut s = timer(StdFb::Ton);
        s[0] = Value::Bool(true);
        s[1] = Value::Time(5 * S);
        let mut wake = None;
        run_std_fb(StdFb::Ton, &mut s, 10 * S, &mut wake);
        assert_eq!(wake, Some(15 * S));
    }

    #[test]
    fn edge_triggers_follow_the_standard() {
        let mut r = timer(StdFb::RTrig);
        let mut f = timer(StdFb::FTrig);
        let mut rising = timer(StdFb::Rising);
        let step = |s: &mut Vec<Value>, fb, clk| {
            s[0] = Value::Bool(clk);
            run_std_fb(fb, s, 0, &mut None);
            s[1].as_bool()
        };
        // R_TRIG fires on the first call if CLK is already TRUE; F_TRIG if CLK is FALSE.
        assert!(step(&mut r, StdFb::RTrig, true));
        assert!(!step(&mut r, StdFb::RTrig, true));
        assert!(step(&mut f, StdFb::FTrig, false));
        assert!(!step(&mut f, StdFb::FTrig, false));
        assert!(!step(&mut f, StdFb::FTrig, true));
        assert!(step(&mut f, StdFb::FTrig, false));
        // RISING never fires on the first call.
        assert!(!step(&mut rising, StdFb::Rising, true));
        assert!(!step(&mut rising, StdFb::Rising, false));
        assert!(step(&mut rising, StdFb::Rising, true));
    }

    #[test]
    fn counters() {
        let mut c = timer(StdFb::Ctu);
        c[2] = Value::Int(2);
        for (cu, q, cv) in [
            (true, false, 1),
            (true, false, 1),
            (false, false, 1),
            (true, true, 2),
        ] {
            c[0] = Value::Bool(cu);
            run_std_fb(StdFb::Ctu, &mut c, 0, &mut None);
            assert_eq!((c[3].as_bool(), c[4].as_int()), (q, cv));
        }
        c[1] = Value::Bool(true);
        run_std_fb(StdFb::Ctu, &mut c, 0, &mut None);
        assert_eq!(c[4].as_int(), 0);
    }

    #[test]
    fn operators() {
        use Value::*;
        assert_eq!(binop(BinOp::Div, &Int(-7), &Int(2)), Ok(Int(-3)));
        assert_eq!(binop(BinOp::Mod, &Int(7), &Int(0)), Ok(Int(0)));
        assert!(binop(BinOp::Div, &Int(1), &Int(0)).is_err());
        assert_eq!(binop(BinOp::Add, &Int(1), &Real(0.5)), Ok(Real(1.5)));
        assert_eq!(binop(BinOp::Mul, &Time(S), &Int(3)), Ok(Time(3 * S)));
        assert_eq!(binop(BinOp::Lt, &Time(S), &Time(2 * S)), Ok(Bool(true)));
    }

    #[test]
    fn conversions_and_strings() {
        use Value::*;
        assert_eq!(convert(&Real(2.5), Ty::Real, Ty::Int), Int(3));
        assert_eq!(convert(&Time(1_500_000), Ty::Time, Ty::DInt), Int(1500));
        assert_eq!(convert(&Int(90_000), Ty::DInt, Ty::Time), Time(90_000_000));
        assert_eq!(convert(&Int(70_000), Ty::DInt, Ty::Int), Int(4464));
        let mut reqs = Vec::new();
        let mut env = ScanEnv {
            now: 0,
            clock: WallClock::default(),
            requests: &mut reqs,
            budget: 100,
            wake: None,
        };
        let s = |x: &str| Str(Arc::from(x));
        assert_eq!(
            call_fn(StdFn::Mid, &[s("ABCDE"), Int(2), Int(2)], &mut env),
            Ok(s("BC"))
        );
        assert_eq!(
            call_fn(StdFn::Find, &[s("ABCBC"), s("BC")], &mut env),
            Ok(Int(2))
        );
        assert_eq!(
            call_fn(StdFn::Insert, &[s("ABC"), s("XY"), Int(2)], &mut env),
            Ok(s("ABXYC"))
        );
        assert_eq!(
            call_fn(StdFn::Delete, &[s("ABCDE"), Int(3), Int(2)], &mut env),
            Ok(s("AE"))
        );
        assert_eq!(
            call_fn(
                StdFn::Replace,
                &[s("ABCDE"), s("X"), Int(2), Int(3)],
                &mut env
            ),
            Ok(s("ABXE"))
        );
        assert_eq!(
            call_fn(StdFn::Rol(Ty::Byte), &[Int(0x81), Int(1)], &mut env),
            Ok(Int(0x03))
        );
    }
}
