//! Compiled programs: bytecode, slot layout and entity bindings. Produced by [`crate::compile`]
//! and executed by [`crate::vm`].

use std::sync::Arc;

use crate::ast::Span;
use crate::value::{Ty, Value};

/// Where a variable lives: in the current frame (relative to its base), at an absolute slot of
/// the program instance (function regions), or in the unit's global variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Addr {
    Rel(u32),
    Abs(u32),
    Glob(u32),
}

/// The standard function blocks of IEC 61131-3 §6.6.3.5, plus enbygg's edge detectors that
/// ignore the first execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StdFb {
    Ton,
    Tof,
    Tp,
    RTrig,
    FTrig,
    Sr,
    Rs,
    Ctu,
    Ctd,
    Ctud,
    /// enbygg: rising edge, never on the first execution after a (re)start.
    Rising,
    /// enbygg: falling edge, never on the first execution after a (re)start.
    Falling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldClass {
    Input,
    Output,
    Internal,
}

/// One field of a standard function block's instance.
pub struct FbField {
    pub name: &'static str,
    pub ty: Ty,
    pub class: FieldClass,
}

const fn f(name: &'static str, ty: Ty, class: FieldClass) -> FbField {
    FbField { name, ty, class }
}

use FieldClass::{Input as I, Internal as N, Output as O};

const TIMER: &[FbField] = &[
    f("IN", Ty::Bool, I),
    f("PT", Ty::Time, I),
    f("Q", Ty::Bool, O),
    f("ET", Ty::Time, O),
    f("_START", Ty::Time, N),
    f("_RUN", Ty::Bool, N),
    f("_PREV", Ty::Bool, N),
];
const TRIG: &[FbField] = &[
    f("CLK", Ty::Bool, I),
    f("Q", Ty::Bool, O),
    f("_M", Ty::Bool, N),
    f("_INIT", Ty::Bool, N),
];
const SR: &[FbField] = &[
    f("S1", Ty::Bool, I),
    f("R", Ty::Bool, I),
    f("Q1", Ty::Bool, O),
];
const RS: &[FbField] = &[
    f("S", Ty::Bool, I),
    f("R1", Ty::Bool, I),
    f("Q1", Ty::Bool, O),
];
const CTU: &[FbField] = &[
    f("CU", Ty::Bool, I),
    f("R", Ty::Bool, I),
    f("PV", Ty::Int, I),
    f("Q", Ty::Bool, O),
    f("CV", Ty::Int, O),
    f("_MU", Ty::Bool, N),
];
const CTD: &[FbField] = &[
    f("CD", Ty::Bool, I),
    f("LD", Ty::Bool, I),
    f("PV", Ty::Int, I),
    f("Q", Ty::Bool, O),
    f("CV", Ty::Int, O),
    f("_MD", Ty::Bool, N),
];
const CTUD: &[FbField] = &[
    f("CU", Ty::Bool, I),
    f("CD", Ty::Bool, I),
    f("R", Ty::Bool, I),
    f("LD", Ty::Bool, I),
    f("PV", Ty::Int, I),
    f("QU", Ty::Bool, O),
    f("QD", Ty::Bool, O),
    f("CV", Ty::Int, O),
    f("_MU", Ty::Bool, N),
    f("_MD", Ty::Bool, N),
];

impl StdFb {
    pub fn parse(name: &str) -> Option<StdFb> {
        Some(match name.to_ascii_uppercase().as_str() {
            "TON" => StdFb::Ton,
            "TOF" => StdFb::Tof,
            "TP" => StdFb::Tp,
            "R_TRIG" => StdFb::RTrig,
            "F_TRIG" => StdFb::FTrig,
            "SR" => StdFb::Sr,
            "RS" => StdFb::Rs,
            "CTU" => StdFb::Ctu,
            "CTD" => StdFb::Ctd,
            "CTUD" => StdFb::Ctud,
            "RISING" => StdFb::Rising,
            "FALLING" => StdFb::Falling,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            StdFb::Ton => "TON",
            StdFb::Tof => "TOF",
            StdFb::Tp => "TP",
            StdFb::RTrig => "R_TRIG",
            StdFb::FTrig => "F_TRIG",
            StdFb::Sr => "SR",
            StdFb::Rs => "RS",
            StdFb::Ctu => "CTU",
            StdFb::Ctd => "CTD",
            StdFb::Ctud => "CTUD",
            StdFb::Rising => "RISING",
            StdFb::Falling => "FALLING",
        }
    }

    pub fn fields(self) -> &'static [FbField] {
        match self {
            StdFb::Ton | StdFb::Tof | StdFb::Tp => TIMER,
            StdFb::RTrig | StdFb::FTrig | StdFb::Rising | StdFb::Falling => TRIG,
            StdFb::Sr => SR,
            StdFb::Rs => RS,
            StdFb::Ctu => CTU,
            StdFb::Ctd => CTD,
            StdFb::Ctud => CTUD,
        }
    }

    pub fn is_timer(self) -> bool {
        matches!(self, StdFb::Ton | StdFb::Tof | StdFb::Tp)
    }
}

/// Standard and enbygg functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StdFn {
    Abs,
    Sqrt,
    Ln,
    Log,
    Exp,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Expt,
    Trunc,
    Max,
    Min,
    Limit,
    Sel,
    Mux,
    Shl(Ty),
    Shr(Ty),
    Rol(Ty),
    Ror(Ty),
    Len,
    Left,
    Right,
    Mid,
    Concat,
    Insert,
    Delete,
    Replace,
    Find,
    /// `X_TO_Y` and `TO_Y`.
    Conv(Ty, Ty),
    /// enbygg: the time of day at the start of the current cycle.
    NowTod,
    /// enbygg: ISO weekday at the start of the current cycle, 1 = Monday .. 7 = Sunday.
    Weekday,
    /// enbygg: `CALL_SERVICE('light.turn_on', 'light.hallway', '{"brightness_pct": 30}')`.
    CallService,
    /// enbygg: `NOTIFY('phone', 'Front door opened!')`.
    Notify,
}

/// One bytecode instruction.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Const(u32),
    Load(Addr),
    /// Pop and store, normalised to the type.
    Store(Addr, Ty),
    /// Pop an index; push `base[index]`.
    LoadIdx {
        base: Addr,
        lo: i64,
        len: u32,
    },
    /// Pop a value, then an index; store.
    StoreIdx {
        base: Addr,
        lo: i64,
        len: u32,
        ty: Ty,
    },
    Neg,
    Not,
    /// Bitwise NOT of a bit string of this type.
    BitNot(Ty),
    Bin(crate::ast::BinOp),
    Jmp(u32),
    /// Pop; jump if false.
    Jz(u32),
    Pop,
    /// Push a copy of the value `n` places below the top of the stack (0 = top).
    Pick(u8),
    /// Call a standard function with this many arguments on the stack; push the result.
    CallFn(StdFn, u8),
    /// Run a standard function block whose instance starts at this frame-relative slot.
    CallStdFb(StdFb, u32),
    /// Run a user function block (index into [`ProgramCode::fb_entry`]) at this relative slot.
    CallFb(u32, u32),
    /// Run a user function (index into [`ProgramCode::functions`]).
    CallUserFn(u32),
    /// Return from the current function, function block or program.
    Ret,
}

/// Information about one slot, for initialisation, monitoring, RETAIN and online change.
#[derive(Clone, Debug)]
pub struct SlotInfo {
    /// Dotted path, e.g. `off_delay.Q` or `table[2]`.
    pub path: String,
    pub ty: Ty,
    pub init: Value,
    pub retain: bool,
    /// Shown in monitoring (false for function block internals and temporaries).
    pub visible: bool,
}

/// A user function's static region in the instance's slots.
#[derive(Clone, Debug)]
pub struct FnRegion {
    pub entry: u32,
    pub base: u32,
    pub size: u32,
    /// Slot (absolute) of the return value.
    pub ret: u32,
    /// Slots (absolute) re-initialised on every call: locals and the return value.
    pub reset: Vec<u32>,
}

/// How an entity binding reads or writes the entity.
#[derive(Clone, Debug, PartialEq)]
pub enum BindKind {
    /// BOOL from the state: on, open, home, playing, … are TRUE.
    Truthy,
    /// BOOL: whether the state equals this text.
    StateIs(String),
    /// The state parsed as a number, or the raw text for STRING.
    State,
    /// An attribute's value.
    Attribute(String),
    /// BOOL: whether the entity exists with a real value (not `unavailable` or `unknown`).
    /// Read only.
    Known,
}

#[derive(Clone, Debug)]
pub struct Binding {
    pub addr: Addr,
    pub ty: Ty,
    pub entity: String,
    pub kind: BindKind,
    /// Extra service data for outputs, e.g. `brightness_pct := 60`.
    pub data: serde_json::Map<String, serde_json::Value>,
    pub var: String,
    pub span: Span,
}

/// How a program instance is scheduled.
#[derive(Clone, Debug, PartialEq)]
pub enum TaskKind {
    /// IEC cyclic task: run every `interval` µs.
    Cyclic { interval: i64 },
    /// IEC event task: run once on each rising edge of a global BOOL.
    Single { trigger: Addr },
    /// enbygg: run when a bound input changes or a timer or time of day falls due. Gives the
    /// same results as a cyclic task with an infinitely short interval, without polling.
    OnChange,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskSpec {
    pub name: String,
    pub kind: TaskKind,
    /// IEC: 0 is the highest priority.
    pub priority: i64,
}

/// One compiled program (type), ready to be instantiated.
#[derive(Debug)]
pub struct ProgramCode {
    pub name: String,
    pub title: Option<String>,
    pub slots: Vec<SlotInfo>,
    pub code: Vec<Op>,
    /// Source line of each instruction, for run-time error messages.
    pub lines: Vec<u32>,
    pub consts: Vec<Value>,
    /// Entry point of each user function block type.
    pub fb_entry: Vec<u32>,
    pub functions: Vec<FnRegion>,
    pub inputs: Vec<Binding>,
    pub outputs: Vec<Binding>,
    /// Times of day (µs since midnight) the program compares `NOW_TOD()` with: an on-change
    /// task runs at each of them.
    pub tod_wakes: Vec<i64>,
    /// Why a cyclic task must scan this program on every cycle instead of skipping the scans
    /// that would change nothing, e.g. `line 12: reads a timer's elapsed time (ET)`. Empty
    /// when it can run event-driven.
    pub event_blockers: Vec<String>,
    /// The mode chosen for this program: its `{events '...'}` pragma or the default.
    pub events: EventMode,
}

/// How a cyclic task schedules a program that can come to rest (see `docs/design.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EventMode {
    /// Scan on every cycle, as IEC 61131-3 describes.
    Off,
    /// Skip the cycles whose scan would change nothing. The program still scans on the task's
    /// own cycle ticks, so it sees inputs exactly when the cyclic task would and its outputs
    /// are identical; only the idle scans are left out.
    #[default]
    Exact,
    /// Like `Exact`, but an input change or due timer scans at once instead of on the next
    /// tick, and the cycle restarts from there. Reacts faster than the cycle, and sees pulses
    /// shorter than it.
    Fast,
}

impl EventMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "off" | "cyclic" | "none" => Some(Self::Off),
            "exact" | "on" | "auto" => Some(Self::Exact),
            "fast" => Some(Self::Fast),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Exact => "exact",
            Self::Fast => "fast",
        }
    }
}

/// A program instance within a unit.
#[derive(Clone, Debug)]
pub struct InstanceSpec {
    pub name: String,
    pub code: Arc<ProgramCode>,
    pub task: TaskSpec,
}

/// A compiled source file: its globals and program instances.
#[derive(Clone, Debug, Default)]
pub struct CompiledUnit {
    pub globals: Vec<SlotInfo>,
    pub global_inputs: Vec<Binding>,
    pub global_outputs: Vec<Binding>,
    pub instances: Vec<InstanceSpec>,
}

impl CompiledUnit {
    /// The entities the unit reads and those it writes, each sorted and once.
    pub fn entities(&self) -> (Vec<String>, Vec<String>) {
        let mut inputs = std::collections::BTreeSet::new();
        let mut outputs = std::collections::BTreeSet::new();
        let programs = self.instances.iter().map(|i| &i.code);
        for b in self
            .global_inputs
            .iter()
            .chain(programs.clone().flat_map(|c| &c.inputs))
        {
            inputs.insert(b.entity.clone());
        }
        for b in self
            .global_outputs
            .iter()
            .chain(programs.flat_map(|c| &c.outputs))
        {
            outputs.insert(b.entity.clone());
        }
        (inputs.into_iter().collect(), outputs.into_iter().collect())
    }
}
