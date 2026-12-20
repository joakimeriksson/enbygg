//! Type-checking compiler from the Structured Text syntax tree to bytecode.
//!
//! Each program type is compiled together with the function blocks and functions it uses.
//! Variables live in a flat slot array per program instance: a function block instance occupies
//! a contiguous range (inputs, outputs, then internal state), and each user function gets a
//! static region, which is sound because IEC 61131-3 forbids recursion.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::ast::*;
use crate::code::*;
use crate::value::{Ty, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct CompileError {
    pub span: Span,
    pub message: String,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.span, self.message)
    }
}

impl std::error::Error for CompileError {}

type Result<T> = std::result::Result<T, CompileError>;

fn err<T>(span: Span, message: impl Into<String>) -> Result<T> {
    Err(CompileError {
        span,
        message: message.into(),
    })
}

/// Compiler settings.
#[derive(Clone, Debug)]
pub struct Options {
    /// The task for programs that no `CONFIGURATION` (or `{task}` pragma) assigns one to.
    pub default_task: TaskSpec,
    /// How cyclic tasks treat programs that can rest, unless a program's `{events '...'}`
    /// pragma says otherwise.
    pub events: EventMode,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            default_task: TaskSpec {
                name: "default".into(),
                kind: TaskKind::Cyclic { interval: 100_000 },
                priority: i64::MAX,
            },
            events: EventMode::default(),
        }
    }
}

/// The static type of an expression. Untyped numeric literals adapt to their context.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ETy {
    T(Ty),
    IntLit,
    RealLit,
}

impl ETy {
    fn name(self) -> String {
        match self {
            ETy::T(t) => t.name().into(),
            ETy::IntLit => "an integer".into(),
            ETy::RealLit => "a real number".into(),
        }
    }

    fn is_num(self) -> bool {
        match self {
            ETy::T(t) => t.is_num(),
            _ => true,
        }
    }

    fn is_int(self) -> bool {
        match self {
            ETy::T(t) => t.is_int(),
            ETy::IntLit => true,
            ETy::RealLit => false,
        }
    }

    fn is(self, ty: Ty) -> bool {
        self == ETy::T(ty)
    }

    fn assignable_to(self, target: Ty) -> bool {
        match self {
            ETy::T(t) => t.assignable_to(target),
            ETy::IntLit => target.is_num(),
            ETy::RealLit => target.is_real(),
        }
    }

    fn common(a: ETy, b: ETy) -> Option<ETy> {
        match (a, b) {
            (ETy::T(x), ETy::T(y)) => Ty::common(x, y).map(ETy::T),
            (ETy::T(t), ETy::IntLit) | (ETy::IntLit, ETy::T(t)) if t.is_num() => Some(ETy::T(t)),
            (ETy::T(t), ETy::RealLit) | (ETy::RealLit, ETy::T(t)) if t.is_real() => Some(ETy::T(t)),
            (ETy::T(t), ETy::RealLit) | (ETy::RealLit, ETy::T(t)) if t.is_int() => {
                Some(ETy::T(Ty::LReal))
            }
            (ETy::IntLit, ETy::IntLit) => Some(ETy::IntLit),
            (ETy::RealLit | ETy::IntLit, ETy::RealLit | ETy::IntLit) => Some(ETy::RealLit),
            _ => None,
        }
    }

    fn concrete(self) -> Ty {
        match self {
            ETy::T(t) => t,
            ETy::IntLit => Ty::LInt,
            ETy::RealLit => Ty::LReal,
        }
    }
}

/// A variable's type.
#[derive(Clone, Debug, PartialEq)]
enum VarTy {
    Elem(Ty),
    Array { elem: Ty, lo: i64, len: u32 },
    Fb(FbRef),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum FbRef {
    Std(StdFb),
    User(usize),
}

#[derive(Clone, Debug)]
struct Sym {
    addr: Addr,
    vty: VarTy,
    class: VarClass,
    constant: bool,
    const_value: Option<Value>,
}

/// The layout of a user function block type.
#[derive(Clone, Debug)]
struct FbLayout {
    name: String,
    slots: Vec<SlotInfo>,
    /// Field name (lowercase) → symbol with an address relative to the instance.
    fields: HashMap<String, Sym>,
    /// Inputs and in-outs in declaration order (lowercase names), for positional calls.
    inputs: Vec<String>,
}

/// Compile a parsed unit.
pub fn compile(unit: &Unit, opts: &Options) -> Result<CompiledUnit> {
    let mut pous: HashMap<String, &Pou> = HashMap::new();
    for pou in &unit.pous {
        if StdFb::parse(&pou.name).is_some() || Ty::parse(&pou.name).is_some() {
            return err(
                pou.span,
                format!("`{}` is a standard name and cannot be redefined", pou.name),
            );
        }
        if pous.insert(pou.name.to_ascii_lowercase(), pou).is_some() {
            return err(pou.span, format!("`{}` is defined twice", pou.name));
        }
    }

    // Globals.
    let mut out = CompiledUnit::default();
    let mut globals: HashMap<String, Sym> = HashMap::new();
    let mut global_decls = Vec::new();
    for block in &unit.globals {
        for decl in &block.vars {
            let key = decl.name.to_ascii_lowercase();
            if globals.contains_key(&key) {
                return err(
                    decl.span,
                    format!("global `{}` is declared twice", decl.name),
                );
            }
            let vty = elem_or_array(&decl.ty, decl.span, &pous)?;
            let base = out.globals.len() as u32;
            push_var_slots(
                &mut out.globals,
                &decl.name,
                &vty,
                decl.init.as_ref(),
                block,
                &|n| {
                    globals
                        .get(&n.to_ascii_lowercase())
                        .and_then(|s| s.const_value.clone())
                },
            )?;
            let const_value = block
                .constant
                .then(|| out.globals[base as usize].init.clone());
            globals.insert(
                key,
                Sym {
                    addr: Addr::Glob(base),
                    vty,
                    class: VarClass::Global,
                    constant: block.constant,
                    const_value,
                },
            );
            global_decls.push(decl);
        }
    }

    // Program instances and their tasks.
    let mut wanted: Vec<(String, String, TaskSpec, Span)> = Vec::new();
    if let Some(config) = &unit.config {
        let mut tasks = HashMap::new();
        for t in &config.tasks {
            let spec = task_spec(t, &globals)?;
            if tasks.insert(t.name.to_ascii_lowercase(), spec).is_some() {
                return err(t.span, format!("task `{}` is declared twice", t.name));
            }
        }
        for p in &config.programs {
            let task = match &p.task {
                Some(name) => match tasks.get(&name.to_ascii_lowercase()) {
                    Some(t) => t.clone(),
                    None => return err(p.span, format!("no task named `{name}`")),
                },
                None => opts.default_task.clone(),
            };
            wanted.push((p.name.clone(), p.ty.clone(), task, p.span));
        }
    } else {
        for pou in unit.pous.iter().filter(|p| p.kind == PouKind::Program) {
            let task = pou_task(pou, opts)?;
            wanted.push((pou.name.clone(), pou.name.clone(), task, pou.span));
        }
    }

    let mut compiled: HashMap<String, Arc<ProgramCode>> = HashMap::new();
    let mut assigned_globals = HashSet::new();
    let mut names = HashSet::new();
    for (name, ty, task, span) in wanted {
        if !names.insert(name.to_ascii_lowercase()) {
            return err(span, format!("program instance `{name}` is declared twice"));
        }
        let key = ty.to_ascii_lowercase();
        let code = match compiled.get(&key) {
            Some(c) => c.clone(),
            None => {
                let Some(pou) = pous.get(&key) else {
                    return err(span, format!("no PROGRAM named `{ty}`"));
                };
                if pou.kind != PouKind::Program {
                    return err(span, format!("`{ty}` is not a PROGRAM"));
                }
                let mut c = Compiler::new(&pous, &globals);
                let mut code = c.program(pou)?;
                code.events = pou_events(pou)?.unwrap_or(opts.events);
                let code = Arc::new(code);
                assigned_globals.extend(c.assigned_globals);
                compiled.insert(key, code.clone());
                code
            }
        };
        out.instances.push(InstanceSpec { name, code, task });
    }

    // Global entity bindings: outputs if any program writes them, inputs otherwise.
    for decl in global_decls {
        let sym = &globals[&decl.name.to_ascii_lowercase()];
        let has = decl
            .pragmas
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case("entity"));
        let (Addr::Glob(idx), VarTy::Elem(ty)) = (sym.addr, &sym.vty) else {
            if has {
                return err(
                    decl.span,
                    "only elementary variables can be bound to entities",
                );
            }
            continue;
        };
        if let Some(b) = binding(decl, sym.addr, *ty)? {
            if assigned_globals.contains(&idx) && b.kind == BindKind::Known {
                return err(decl.span, "a `known` binding is read only");
            }
            if assigned_globals.contains(&idx) {
                out.global_outputs.push(b);
            } else {
                out.global_inputs.push(b);
            }
        }
    }
    Ok(out)
}

/// A program's `{events 'exact'}`, `{events 'fast'}` or `{events 'off'}` pragma.
fn pou_events(pou: &Pou) -> Result<Option<EventMode>> {
    let Some(p) = pou
        .pragmas
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("events"))
    else {
        return Ok(None);
    };
    match p.first().as_deref().and_then(EventMode::parse) {
        Some(m) => Ok(Some(m)),
        None => err(
            p.span,
            "use {events 'exact'} (skip idle scans), {events 'fast'} or {events 'off'}",
        ),
    }
}

/// The task of a program without a configuration: `{task 'on_change'}`,
/// `{task 'cyclic' interval := T#50ms priority := 2}`, or the default.
fn pou_task(pou: &Pou, opts: &Options) -> Result<TaskSpec> {
    let Some(p) = pou
        .pragmas
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("task"))
    else {
        return Ok(opts.default_task.clone());
    };
    let mut spec = TaskSpec {
        name: pou.name.clone(),
        kind: TaskKind::OnChange,
        priority: i64::MAX,
    };
    match p.first().unwrap_or_default().to_ascii_lowercase().as_str() {
        "on_change" | "event" => {}
        "cyclic" => spec.kind = TaskKind::Cyclic { interval: 100_000 },
        _ => {
            return err(
                p.span,
                "use {task 'on_change'} or {task 'cyclic' interval := T#100ms}",
            );
        }
    }
    for (k, v) in p.named() {
        match (k.to_ascii_lowercase().as_str(), v) {
            ("interval", Literal::Time(t)) if *t > 0 => {
                spec.kind = TaskKind::Cyclic { interval: *t };
            }
            ("priority", Literal::Int(i, _)) => spec.priority = *i,
            _ => return err(p.span, format!("invalid task setting `{k}`")),
        }
    }
    Ok(spec)
}

fn task_spec(t: &TaskDecl, globals: &HashMap<String, Sym>) -> Result<TaskSpec> {
    let priority = match &t.priority {
        Some(Expr::Lit(Literal::Int(i, _), _)) => *i,
        Some(e) => return err(e.span(), "PRIORITY must be an integer constant"),
        None => 0,
    };
    let kind = match (&t.interval, &t.single) {
        (Some(Expr::Lit(Literal::Time(us), _)), None) if *us > 0 => {
            TaskKind::Cyclic { interval: *us }
        }
        (Some(e), None) => return err(e.span(), "INTERVAL must be a positive TIME constant"),
        (None, Some(Expr::Name(n, span))) => match globals.get(&n.to_ascii_lowercase()) {
            Some(Sym {
                addr,
                vty: VarTy::Elem(Ty::Bool),
                ..
            }) => TaskKind::Single { trigger: *addr },
            _ => {
                return err(
                    *span,
                    format!("SINGLE needs a global BOOL variable; `{n}` is not one"),
                );
            }
        },
        (None, Some(e)) => return err(e.span(), "SINGLE must name a global BOOL variable"),
        (Some(_), Some(_)) => return err(t.span, "a task has INTERVAL or SINGLE, not both"),
        (None, None) => return err(t.span, "a task needs INTERVAL or SINGLE"),
    };
    Ok(TaskSpec {
        name: t.name.clone(),
        kind,
        priority,
    })
}

/// The binding a variable's `{entity ...}` pragma declares.
fn binding(decl: &VarDecl, addr: Addr, ty: Ty) -> Result<Option<Binding>> {
    let Some(p) = decl
        .pragmas
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("entity"))
    else {
        return Ok(None);
    };
    let Some(entity) = p.first() else {
        return err(p.span, "write the entity id: {entity 'light.hallway'}");
    };
    if enbygg_core::EntityId::parse(&entity).is_err() {
        return err(
            p.span,
            format!("`{entity}` is not a valid entity id (domain.object_id)"),
        );
    }
    let mut kind = if ty == Ty::Bool {
        BindKind::Truthy
    } else {
        BindKind::State
    };
    for a in p
        .args
        .iter()
        .filter_map(|a| match a {
            PragmaArg::Value(l) => Some(l.as_text()),
            PragmaArg::Named(..) => None,
        })
        .skip(1)
    {
        if a.eq_ignore_ascii_case("known") {
            if ty != Ty::Bool {
                return err(p.span, "`known` needs a BOOL variable");
            }
            kind = BindKind::Known;
        } else {
            return err(
                p.span,
                format!("unknown entity option `{a}`; did you mean `known`?"),
            );
        }
    }
    let mut data = serde_json::Map::new();
    for (k, v) in p.named() {
        match k.to_ascii_lowercase().as_str() {
            "is" if ty == Ty::Bool => kind = BindKind::StateIs(v.as_text()),
            "is" => return err(p.span, "`is` needs a BOOL variable"),
            "attribute" => kind = BindKind::Attribute(v.as_text()),
            _ => {
                data.insert(k.to_string(), literal_json(v));
            }
        }
    }
    Ok(Some(Binding {
        addr,
        ty,
        entity,
        kind,
        data,
        var: decl.name.clone(),
        span: decl.span,
    }))
}

fn literal_json(l: &Literal) -> serde_json::Value {
    match l {
        Literal::Bool(b) => (*b).into(),
        Literal::Int(i, _) => (*i).into(),
        Literal::Real(r, _) => serde_json::Number::from_f64(*r)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Literal::Time(t) | Literal::Tod(t) => (*t / 1_000_000).into(),
        Literal::Str(s) => s.clone().into(),
    }
}

fn elem_or_array(ty: &TypeRef, span: Span, pous: &HashMap<String, &Pou>) -> Result<VarTy> {
    match ty {
        TypeRef::Named(n) => match Ty::parse(n) {
            Some(t) => Ok(VarTy::Elem(t)),
            None if StdFb::parse(n).is_some() || pous.contains_key(&n.to_ascii_lowercase()) => {
                err(span, "function block instances cannot be global")
            }
            None => err(span, format!("unknown type `{n}`")),
        },
        TypeRef::Array { lo, hi, elem } => match elem.as_ref() {
            TypeRef::Named(n) => match Ty::parse(n) {
                Some(t) => Ok(VarTy::Array {
                    elem: t,
                    lo: *lo,
                    len: (hi - lo + 1) as u32,
                }),
                None => err(span, "arrays of function blocks are not supported"),
            },
            TypeRef::Array { .. } => err(span, "arrays of arrays are not supported"),
        },
    }
}

/// Evaluate a constant expression (initial values, CASE labels).
fn const_eval(e: &Expr, consts: &dyn Fn(&str) -> Option<Value>) -> Result<Value> {
    Ok(match e {
        Expr::Lit(l, _) => literal_value(l),
        Expr::Name(n, span) => match consts(n) {
            Some(v) => v,
            None => return err(*span, format!("`{n}` is not a constant")),
        },
        Expr::Unary(UnOp::Neg, inner, _) => match const_eval(inner, consts)? {
            Value::Int(i) => Value::Int(-i),
            Value::Real(r) => Value::Real(-r),
            Value::Time(t) => Value::Time(-t),
            _ => return err(e.span(), "cannot negate this constant"),
        },
        Expr::Unary(UnOp::Not, inner, _) => Value::Bool(!const_eval(inner, consts)?.as_bool()),
        Expr::Binary(op, a, b, span) => {
            let (a, b) = (const_eval(a, consts)?, const_eval(b, consts)?);
            match crate::vm::binop(*op, &a, &b) {
                Ok(v) => v,
                Err(m) => return err(*span, m),
            }
        }
        _ => return err(e.span(), "initial values must be constants"),
    })
}

fn literal_value(l: &Literal) -> Value {
    match l {
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Int(i, _) => Value::Int(*i),
        Literal::Real(r, _) => Value::Real(*r),
        Literal::Time(t) | Literal::Tod(t) => Value::Time(*t),
        Literal::Str(s) => Value::Str(Arc::from(s.as_str())),
    }
}

fn literal_ety(l: &Literal, span: Span) -> Result<ETy> {
    Ok(match l {
        Literal::Bool(_) => ETy::T(Ty::Bool),
        Literal::Int(_, None) => ETy::IntLit,
        Literal::Real(_, None) => ETy::RealLit,
        Literal::Int(_, Some(t)) | Literal::Real(_, Some(t)) => match Ty::parse(t) {
            Some(t) => ETy::T(t),
            None => return err(span, format!("unknown type `{t}`")),
        },
        Literal::Time(_) => ETy::T(Ty::Time),
        Literal::Tod(_) => ETy::T(Ty::Tod),
        Literal::Str(_) => ETy::T(Ty::String),
    })
}

fn check_const_type(v: &Value, ty: Ty, span: Span) -> Result<()> {
    let ok = match v {
        Value::Bool(_) => ty == Ty::Bool,
        Value::Int(_) => ty.is_num(),
        Value::Real(_) => ty.is_real(),
        Value::Time(_) => matches!(ty, Ty::Time | Ty::Tod),
        Value::Str(_) => ty == Ty::String,
    };
    if ok {
        Ok(())
    } else {
        err(span, format!("the initial value does not fit type {ty}"))
    }
}

/// Append the slots of an elementary or array variable.
fn push_var_slots(
    slots: &mut Vec<SlotInfo>,
    path: &str,
    vty: &VarTy,
    init: Option<&Expr>,
    block: &VarBlock,
    consts: &dyn Fn(&str) -> Option<Value>,
) -> Result<()> {
    let retain = block.retain == Retain::Retain;
    match vty {
        VarTy::Elem(ty) => {
            let value = match init {
                Some(e) => {
                    let v = const_eval(e, consts)?;
                    check_const_type(&v, *ty, e.span())?;
                    ty.normalize(v)
                }
                None => ty.default_value(),
            };
            slots.push(SlotInfo {
                path: path.to_string(),
                ty: *ty,
                init: value,
                retain,
                visible: true,
            });
        }
        VarTy::Array { elem, lo, len } => {
            let mut values = vec![elem.default_value(); *len as usize];
            match init {
                Some(Expr::Call(n, items, span)) if n == "__ARRAY" => {
                    if items.len() > values.len() {
                        return err(
                            *span,
                            format!("{} initial values for {len} elements", items.len()),
                        );
                    }
                    for (slot, item) in values.iter_mut().zip(items) {
                        let v = const_eval(&item.value, consts)?;
                        check_const_type(&v, *elem, item.value.span())?;
                        *slot = elem.normalize(v);
                    }
                }
                Some(e) => {
                    let v = const_eval(e, consts)?;
                    check_const_type(&v, *elem, e.span())?;
                    values = vec![elem.normalize(v); *len as usize];
                }
                None => {}
            }
            for (i, value) in values.into_iter().enumerate() {
                slots.push(SlotInfo {
                    path: format!("{path}[{}]", lo + i as i64),
                    ty: *elem,
                    init: value,
                    retain,
                    visible: true,
                });
            }
        }
        VarTy::Fb(_) => {}
    }
    Ok(())
}

/// Where an assignment writes.
enum LTarget<'e> {
    Plain(Addr, Ty),
    Indexed {
        base: Addr,
        lo: i64,
        len: u32,
        elem: Ty,
        index: &'e Expr,
    },
}

struct LoopCtx {
    /// Operand stack depth inside the loop (values the loop itself keeps on the stack).
    depth: u32,
    breaks: Vec<usize>,
    continues: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum BodyKind {
    Program,
    Fb,
    Function,
}

struct Compiler<'a> {
    pous: &'a HashMap<String, &'a Pou>,
    globals: &'a HashMap<String, Sym>,
    slots: Vec<SlotInfo>,
    code: Vec<Op>,
    lines: Vec<u32>,
    consts: Vec<Value>,
    fb_layouts: Vec<FbLayout>,
    fb_index: HashMap<String, usize>,
    fb_entry: Vec<Option<u32>>,
    functions: Vec<FnRegion>,
    fn_index: HashMap<String, usize>,
    fn_names: Vec<String>,
    /// Per function: inputs in order (lowercase name, type, initial value, absolute slot).
    fn_inputs: Vec<Vec<(String, Ty, Value, u32)>>,
    fn_scope: Vec<HashMap<String, Sym>>,
    fn_ret: Vec<Ty>,
    pending_fns: Vec<usize>,
    assigned_globals: HashSet<u32>,
    assigned_locals: HashSet<String>,
    program_scope: HashMap<String, Sym>,
    tod_wakes: Vec<i64>,
    uses_clock: bool,
    /// `NOW_TOD()` calls, and how many of them are compared with a fixed time of day.
    tod_calls: u32,
    tod_fixed: u32,
    tod_line: u32,
    /// Why a cyclic task cannot skip idle scans for this program (see `ProgramCode`).
    event_blockers: Vec<String>,
    // The body being compiled.
    scope: HashMap<String, Sym>,
    kind: BodyKind,
    fn_name: String,
    line: u32,
    depth: u32,
    loops: Vec<LoopCtx>,
    laying_out: Vec<String>,
}

impl<'a> Compiler<'a> {
    fn new(pous: &'a HashMap<String, &'a Pou>, globals: &'a HashMap<String, Sym>) -> Self {
        Self {
            pous,
            globals,
            slots: Vec::new(),
            code: Vec::new(),
            lines: Vec::new(),
            consts: Vec::new(),
            fb_layouts: Vec::new(),
            fb_index: HashMap::new(),
            fb_entry: Vec::new(),
            functions: Vec::new(),
            fn_index: HashMap::new(),
            fn_names: Vec::new(),
            fn_inputs: Vec::new(),
            fn_scope: Vec::new(),
            fn_ret: Vec::new(),
            pending_fns: Vec::new(),
            assigned_globals: HashSet::new(),
            assigned_locals: HashSet::new(),
            program_scope: HashMap::new(),
            tod_wakes: Vec::new(),
            uses_clock: false,
            tod_calls: 0,
            tod_fixed: 0,
            tod_line: 0,
            event_blockers: Vec::new(),
            scope: HashMap::new(),
            kind: BodyKind::Program,
            fn_name: String::new(),
            line: 0,
            depth: 0,
            loops: Vec::new(),
            laying_out: Vec::new(),
        }
    }

    fn program(&mut self, pou: &Pou) -> Result<ProgramCode> {
        let (slots, scope) = self.layout(pou, BodyKind::Program)?;
        self.slots = slots;
        self.program_scope = scope.clone();
        self.scope = scope;
        self.kind = BodyKind::Program;
        self.body(&pou.body)?;
        self.emit(Op::Ret);

        // Bodies of the function blocks and functions used (each may pull in more).
        let mut next_fb = 0;
        loop {
            if next_fb < self.fb_layouts.len() {
                let idx = next_fb;
                next_fb += 1;
                let fb = self.pous[&self.fb_layouts[idx].name.to_ascii_lowercase()];
                self.scope = self.fb_layouts[idx].fields.clone();
                self.kind = BodyKind::Fb;
                self.fb_entry[idx] = Some(self.code.len() as u32);
                self.body(&fb.body)?;
                self.emit(Op::Ret);
            } else if let Some(idx) = self.pending_fns.pop() {
                let f = self.pous[&self.fn_names[idx]];
                self.scope = self.fn_scope[idx].clone();
                self.kind = BodyKind::Function;
                self.fn_name = self.fn_names[idx].clone();
                self.functions[idx].entry = self.code.len() as u32;
                self.body(&f.body)?;
                self.emit(Op::Ret);
            } else {
                break;
            }
        }

        // Entity bindings of the program's own variables.
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        for block in &pou.vars {
            for decl in &block.vars {
                if !decl
                    .pragmas
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case("entity"))
                {
                    continue;
                }
                let key = decl.name.to_ascii_lowercase();
                let Some(sym) = self.program_scope.get(&key) else {
                    continue;
                };
                let VarTy::Elem(ty) = sym.vty else {
                    return err(
                        decl.span,
                        "only elementary variables can be bound to entities",
                    );
                };
                let Some(b) = binding(decl, sym.addr, ty)? else {
                    continue;
                };
                let writes = matches!(block.class, VarClass::Output)
                    || (block.class == VarClass::Local && self.assigned_locals.contains(&key));
                if writes && b.kind == BindKind::Known {
                    return err(decl.span, "a `known` binding is read only");
                }
                match block.class {
                    VarClass::Input => inputs.push(b),
                    VarClass::Output => outputs.push(b),
                    VarClass::Local if self.assigned_locals.contains(&key) => outputs.push(b),
                    VarClass::Local => inputs.push(b),
                    _ => {
                        return err(
                            decl.span,
                            "bind entities in VAR_INPUT, VAR_OUTPUT, VAR or VAR_GLOBAL",
                        );
                    }
                }
            }
        }
        if self.uses_clock {
            self.tod_wakes.push(0);
        }
        if self.tod_calls > self.tod_fixed {
            self.event_blockers.push(format!(
                "line {}: compares the time of day with something other than a fixed time",
                self.tod_line
            ));
        }
        self.event_blockers.dedup();
        self.tod_wakes.sort_unstable();
        self.tod_wakes.dedup();

        let title = pou
            .pragmas
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case("title"))
            .and_then(Pragma::first);
        let fb_entry = self.fb_entry.iter().map(|e| e.unwrap_or(0)).collect();
        Ok(ProgramCode {
            name: pou.name.clone(),
            title,
            slots: std::mem::take(&mut self.slots),
            code: std::mem::take(&mut self.code),
            lines: std::mem::take(&mut self.lines),
            consts: std::mem::take(&mut self.consts),
            fb_entry,
            functions: std::mem::take(&mut self.functions),
            inputs,
            outputs,
            tod_wakes: std::mem::take(&mut self.tod_wakes),
            event_blockers: std::mem::take(&mut self.event_blockers),
            events: EventMode::default(),
        })
    }

    // --- layout ---

    /// Lay out a POU's variables from slot 0: the slots and the symbol table (addresses
    /// relative to the frame).
    fn layout(
        &mut self,
        pou: &Pou,
        kind: BodyKind,
    ) -> Result<(Vec<SlotInfo>, HashMap<String, Sym>)> {
        let mut slots = Vec::new();
        let mut scope: HashMap<String, Sym> = HashMap::new();
        for block in &pou.vars {
            for decl in &block.vars {
                let key = decl.name.to_ascii_lowercase();
                if scope.contains_key(&key) {
                    return err(decl.span, format!("`{}` is declared twice", decl.name));
                }
                if block.class == VarClass::Global {
                    return err(
                        decl.span,
                        "VAR_GLOBAL belongs outside a POU or in a CONFIGURATION",
                    );
                }
                if block.class == VarClass::External {
                    let Some(g) = self.globals.get(&key) else {
                        return err(decl.span, format!("no global variable `{}`", decl.name));
                    };
                    let declared = self.var_ty(&decl.ty, decl.span, kind)?;
                    if declared != g.vty {
                        return err(
                            decl.span,
                            format!("`{}` has a different type globally", decl.name),
                        );
                    }
                    scope.insert(key, g.clone());
                    continue;
                }
                let vty = self.var_ty(&decl.ty, decl.span, kind)?;
                let base = slots.len() as u32;
                match &vty {
                    VarTy::Fb(fb) => {
                        if decl.init.is_some() {
                            return err(
                                decl.span,
                                "function block instances take no initial value",
                            );
                        }
                        self.push_fb_slots(&mut slots, &decl.name, *fb);
                    }
                    _ => {
                        let globals = self.globals;
                        let lookup = |n: &str| {
                            let k = n.to_ascii_lowercase();
                            scope
                                .get(&k)
                                .or_else(|| globals.get(&k))
                                .and_then(|s| s.const_value.clone())
                        };
                        push_var_slots(
                            &mut slots,
                            &decl.name,
                            &vty,
                            decl.init.as_ref(),
                            block,
                            &lookup,
                        )?;
                    }
                }
                let const_value = if block.constant {
                    if decl.init.is_none() {
                        return err(decl.span, "a CONSTANT needs an initial value");
                    }
                    Some(slots[base as usize].init.clone())
                } else {
                    None
                };
                scope.insert(
                    key,
                    Sym {
                        addr: Addr::Rel(base),
                        vty,
                        class: block.class,
                        constant: block.constant,
                        const_value,
                    },
                );
            }
        }
        Ok((slots, scope))
    }

    fn var_ty(&mut self, ty: &TypeRef, span: Span, kind: BodyKind) -> Result<VarTy> {
        if let TypeRef::Named(n) = ty {
            if let Some(fb) = StdFb::parse(n) {
                if kind == BodyKind::Function {
                    return err(span, "functions cannot contain function block instances");
                }
                return Ok(VarTy::Fb(FbRef::Std(fb)));
            }
            if Ty::parse(n).is_none() {
                let key = n.to_ascii_lowercase();
                match self.pous.get(&key) {
                    Some(p) if p.kind == PouKind::FunctionBlock => {
                        if kind == BodyKind::Function {
                            return err(span, "functions cannot contain function block instances");
                        }
                        return Ok(VarTy::Fb(FbRef::User(self.fb_layout(&key, span)?)));
                    }
                    Some(_) => return err(span, format!("`{n}` is not a function block")),
                    None => {}
                }
            }
        }
        elem_or_array(ty, span, self.pous).or_else(|e| match ty {
            TypeRef::Named(n) => err(
                span,
                format!(
                    "unknown type `{n}`{}",
                    suggest(n, self.pous.keys().map(String::as_str))
                ),
            ),
            _ => Err(e),
        })
    }

    fn push_fb_slots(&self, slots: &mut Vec<SlotInfo>, name: &str, fb: FbRef) {
        match fb {
            FbRef::Std(s) => {
                for field in s.fields() {
                    slots.push(SlotInfo {
                        path: format!("{name}.{}", field.name),
                        ty: field.ty,
                        init: field.ty.default_value(),
                        retain: false,
                        visible: field.class != FieldClass::Internal,
                    });
                }
            }
            FbRef::User(idx) => {
                for s in &self.fb_layouts[idx].slots {
                    slots.push(SlotInfo {
                        path: format!("{name}.{}", s.path),
                        ..s.clone()
                    });
                }
            }
        }
    }

    fn fb_layout(&mut self, key: &str, span: Span) -> Result<usize> {
        if let Some(i) = self.fb_index.get(key) {
            return Ok(*i);
        }
        if self.laying_out.iter().any(|k| k == key) {
            return err(span, format!("function block `{key}` contains itself"));
        }
        self.laying_out.push(key.to_string());
        let pou = self.pous[key];
        let (slots, fields) = self.layout(pou, BodyKind::Fb)?;
        self.laying_out.pop();
        let inputs = pou
            .vars
            .iter()
            .filter(|b| matches!(b.class, VarClass::Input | VarClass::InOut))
            .flat_map(|b| b.vars.iter().map(|d| d.name.to_ascii_lowercase()))
            .collect();
        let idx = self.fb_layouts.len();
        self.fb_layouts.push(FbLayout {
            name: pou.name.clone(),
            slots,
            fields,
            inputs,
        });
        self.fb_entry.push(None);
        self.fb_index.insert(key.to_string(), idx);
        Ok(idx)
    }

    /// The static region of a user function, created on first use.
    fn function(&mut self, key: &str, span: Span) -> Result<usize> {
        if let Some(i) = self.fn_index.get(key) {
            return Ok(*i);
        }
        let pou = self.pous[key];
        let PouKind::Function(ret_ty) = &pou.kind else {
            return err(span, format!("`{}` is not a function", pou.name));
        };
        let ret = match ret_ty {
            TypeRef::Named(n) => match Ty::parse(n) {
                Some(t) => t,
                None => return err(pou.span, "functions return an elementary type"),
            },
            TypeRef::Array { .. } => return err(pou.span, "functions return an elementary type"),
        };
        let (mut slots, mut scope) = self.layout(pou, BodyKind::Function)?;
        if scope.contains_key(key) {
            return err(pou.span, "a variable cannot have the function's name");
        }
        let ret_off = slots.len() as u32;
        slots.push(SlotInfo {
            path: pou.name.clone(),
            ty: ret,
            init: ret.default_value(),
            retain: false,
            visible: false,
        });
        scope.insert(
            key.to_string(),
            Sym {
                addr: Addr::Rel(ret_off),
                vty: VarTy::Elem(ret),
                class: VarClass::Output,
                constant: false,
                const_value: None,
            },
        );
        let base = self.slots.len() as u32;
        let mut inputs = Vec::new();
        for block in pou.vars.iter().filter(|b| b.class == VarClass::Input) {
            for d in &block.vars {
                let k = d.name.to_ascii_lowercase();
                if let Some(Sym {
                    addr: Addr::Rel(off),
                    vty: VarTy::Elem(t),
                    ..
                }) = scope.get(&k)
                {
                    inputs.push((k, *t, slots[*off as usize].init.clone(), base + off));
                } else {
                    return err(d.span, "function inputs must be elementary");
                }
            }
        }
        if pou
            .vars
            .iter()
            .any(|b| matches!(b.class, VarClass::Output | VarClass::InOut))
        {
            return err(
                pou.span,
                "function outputs and VAR_IN_OUT are not supported",
            );
        }
        let size = slots.len() as u32;
        let input_slots: Vec<u32> = inputs.iter().map(|i| i.3).collect();
        let reset = (base..base + size)
            .filter(|s| !input_slots.contains(s))
            .collect();
        for s in slots {
            self.slots.push(SlotInfo {
                path: format!("{}.{}", pou.name, s.path),
                visible: false,
                ..s
            });
        }
        let idx = self.functions.len();
        self.functions.push(FnRegion {
            entry: 0,
            base,
            size,
            ret: base + ret_off,
            reset,
        });
        self.fn_names.push(key.to_string());
        self.fn_inputs.push(inputs);
        self.fn_scope.push(scope);
        self.fn_ret.push(ret);
        self.fn_index.insert(key.to_string(), idx);
        self.pending_fns.push(idx);
        Ok(idx)
    }

    // --- emission ---

    fn emit(&mut self, op: Op) -> usize {
        self.code.push(op);
        self.lines.push(self.line);
        self.code.len() - 1
    }

    fn konst(&mut self, v: Value) -> u32 {
        if let Some(i) = self.consts.iter().position(|c| *c == v) {
            return i as u32;
        }
        self.consts.push(v);
        (self.consts.len() - 1) as u32
    }

    fn here(&self) -> u32 {
        self.code.len() as u32
    }

    fn patch(&mut self, at: usize, target: u32) {
        match &mut self.code[at] {
            Op::Jmp(t) | Op::Jz(t) => *t = target,
            _ => {}
        }
    }

    fn lookup(&self, name: &str, span: Span) -> Result<Sym> {
        let key = name.to_ascii_lowercase();
        if let Some(s) = self.scope.get(&key) {
            return Ok(s.clone());
        }
        if let Some(g) = self.globals.get(&key) {
            return Ok(g.clone());
        }
        let names = self
            .scope
            .keys()
            .chain(self.globals.keys())
            .map(String::as_str);
        err(
            span,
            format!("unknown variable `{name}`{}", suggest(name, names)),
        )
    }

    // --- statements ---

    fn body(&mut self, stmts: &[Stmt]) -> Result<()> {
        for s in stmts {
            self.stmt(s)?;
        }
        Ok(())
    }

    fn stmt(&mut self, s: &Stmt) -> Result<()> {
        match s {
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                self.line = span.line;
                self.assign(target, value, *span)
            }
            Stmt::Call { target, args, span } => {
                self.line = span.line;
                let Expr::Name(name, nspan) = target else {
                    return err(*span, "only names can be called");
                };
                let key = name.to_ascii_lowercase();
                if let Some(sym) = self.scope.get(&key).cloned()
                    && let VarTy::Fb(fb) = sym.vty
                {
                    return self.fb_call(&sym, fb, args, *span);
                }
                self.call(name, args, *nspan)?;
                self.emit(Op::Pop);
                Ok(())
            }
            Stmt::If {
                branches,
                otherwise,
                span,
            } => {
                let mut ends = Vec::new();
                for (cond, body) in branches {
                    self.line = cond.span().line;
                    self.cond(cond)?;
                    let jz = self.emit(Op::Jz(0));
                    self.depth -= 1;
                    self.body(body)?;
                    ends.push(self.emit(Op::Jmp(0)));
                    let next = self.here();
                    self.patch(jz, next);
                }
                let _ = span;
                self.body(otherwise)?;
                let end = self.here();
                for j in ends {
                    self.patch(j, end);
                }
                Ok(())
            }
            Stmt::Case {
                selector,
                arms,
                otherwise,
                span,
            } => {
                self.line = span.line;
                let sel = self.expr(selector)?;
                if !sel.is_int() {
                    return err(
                        selector.span(),
                        format!("CASE needs an integer, found {}", sel.name()),
                    );
                }
                let mut ends = Vec::new();
                for (labels, body) in arms {
                    let mut first = true;
                    for label in labels {
                        // The selector is below the result of the labels so far (if any).
                        let sel_at = if first { 0 } else { 1 };
                        match label {
                            CaseLabel::Value(v) => {
                                self.case_const(v)?;
                                self.emit(Op::Pick(sel_at + 1));
                                self.emit(Op::Bin(BinOp::Eq));
                            }
                            CaseLabel::Range(lo, hi) => {
                                self.emit(Op::Pick(sel_at));
                                self.case_const(lo)?;
                                self.emit(Op::Bin(BinOp::Ge));
                                self.emit(Op::Pick(sel_at + 1));
                                self.case_const(hi)?;
                                self.emit(Op::Bin(BinOp::Le));
                                self.emit(Op::Bin(BinOp::And));
                            }
                        }
                        if !first {
                            self.emit(Op::Bin(BinOp::Or));
                        }
                        first = false;
                    }
                    let jz = self.emit(Op::Jz(0));
                    self.body(body)?;
                    ends.push(self.emit(Op::Jmp(0)));
                    let next = self.here();
                    self.patch(jz, next);
                }
                self.body(otherwise)?;
                let end = self.here();
                for j in ends {
                    self.patch(j, end);
                }
                self.emit(Op::Pop);
                self.depth -= 1;
                Ok(())
            }
            Stmt::For {
                var,
                from,
                to,
                by,
                body,
                span,
            } => {
                self.line = span.line;
                let sym = self.lookup(var, *span)?;
                let VarTy::Elem(vt) = sym.vty else {
                    return err(*span, "the FOR variable must be an integer variable");
                };
                if !vt.is_int() || sym.constant {
                    return err(*span, "the FOR variable must be an integer variable");
                }
                self.mark_assigned(var, &sym);
                // var := from
                self.expect_assignable(from, vt)?;
                self.emit(Op::Store(sym.addr, vt));
                self.depth -= 1;
                // `to` and `by` are evaluated once and kept on the stack: [to, by].
                self.expect_assignable(to, vt)?;
                match by {
                    Some(b) => {
                        self.expect_assignable(b, vt)?;
                    }
                    None => {
                        let one = self.konst(Value::Int(1));
                        self.emit(Op::Const(one));
                        self.depth += 1;
                    }
                }
                let test = self.here();
                // ((by >= 0) AND (var <= to)) OR ((by < 0) AND (var >= to))
                let zero = self.konst(Value::Int(0));
                self.emit(Op::Pick(0));
                self.emit(Op::Const(zero));
                self.emit(Op::Bin(BinOp::Ge));
                self.emit(Op::Load(sym.addr));
                self.emit(Op::Pick(3));
                self.emit(Op::Bin(BinOp::Le));
                self.emit(Op::Bin(BinOp::And));
                self.emit(Op::Pick(1));
                self.emit(Op::Const(zero));
                self.emit(Op::Bin(BinOp::Lt));
                self.emit(Op::Load(sym.addr));
                self.emit(Op::Pick(4));
                self.emit(Op::Bin(BinOp::Ge));
                self.emit(Op::Bin(BinOp::And));
                self.emit(Op::Bin(BinOp::Or));
                let jz = self.emit(Op::Jz(0));
                self.loops.push(LoopCtx {
                    depth: self.depth,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                self.body(body)?;
                let ctx = self.loops.pop().unwrap_or(LoopCtx {
                    depth: 0,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                let inc = self.here();
                self.emit(Op::Load(sym.addr));
                self.emit(Op::Pick(1));
                self.emit(Op::Bin(BinOp::Add));
                self.emit(Op::Store(sym.addr, vt));
                self.emit(Op::Jmp(test));
                let end = self.here();
                self.patch(jz, end);
                for c in ctx.continues {
                    self.patch(c, inc);
                }
                for b in ctx.breaks {
                    self.patch(b, end);
                }
                self.emit(Op::Pop);
                self.emit(Op::Pop);
                self.depth -= 2;
                Ok(())
            }
            Stmt::While { cond, body, span } => {
                self.line = span.line;
                let top = self.here();
                self.cond(cond)?;
                let jz = self.emit(Op::Jz(0));
                self.depth -= 1;
                self.loops.push(LoopCtx {
                    depth: self.depth,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                self.body(body)?;
                self.emit(Op::Jmp(top));
                let end = self.here();
                self.patch(jz, end);
                if let Some(ctx) = self.loops.pop() {
                    for c in ctx.continues {
                        self.patch(c, top);
                    }
                    for b in ctx.breaks {
                        self.patch(b, end);
                    }
                }
                Ok(())
            }
            Stmt::Repeat { body, until, span } => {
                self.line = span.line;
                let top = self.here();
                self.loops.push(LoopCtx {
                    depth: self.depth,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                self.body(body)?;
                let check = self.here();
                self.line = until.span().line;
                self.cond(until)?;
                self.emit(Op::Jz(top));
                self.depth -= 1;
                let end = self.here();
                if let Some(ctx) = self.loops.pop() {
                    for c in ctx.continues {
                        self.patch(c, check);
                    }
                    for b in ctx.breaks {
                        self.patch(b, end);
                    }
                }
                Ok(())
            }
            Stmt::Exit(span) | Stmt::Continue(span) => {
                self.line = span.line;
                let Some(depth) = self.loops.last().map(|l| l.depth) else {
                    return err(*span, "EXIT and CONTINUE belong inside a loop");
                };
                for _ in depth..self.depth {
                    self.emit(Op::Pop);
                }
                let j = self.emit(Op::Jmp(0));
                if let Some(l) = self.loops.last_mut() {
                    if matches!(s, Stmt::Exit(_)) {
                        l.breaks.push(j);
                    } else {
                        l.continues.push(j);
                    }
                }
                Ok(())
            }
            Stmt::Return(span) => {
                self.line = span.line;
                self.emit(Op::Ret);
                Ok(())
            }
        }
    }

    fn case_const(&mut self, e: &Expr) -> Result<()> {
        let scope = &self.scope;
        let globals = self.globals;
        let lookup = |n: &str| {
            let k = n.to_ascii_lowercase();
            scope
                .get(&k)
                .or_else(|| globals.get(&k))
                .and_then(|s| s.const_value.clone())
        };
        let v = const_eval(e, &lookup)?;
        if !matches!(v, Value::Int(_)) {
            return err(e.span(), "CASE labels must be integer constants");
        }
        let k = self.konst(v);
        self.emit(Op::Const(k));
        Ok(())
    }

    fn mark_assigned(&mut self, name: &str, sym: &Sym) {
        match sym.addr {
            Addr::Glob(i) => {
                self.assigned_globals.insert(i);
            }
            Addr::Rel(_) if self.kind == BodyKind::Program => {
                self.assigned_locals.insert(name.to_ascii_lowercase());
            }
            _ => {}
        }
    }

    fn lvalue<'e>(&mut self, target: &'e Expr) -> Result<LTarget<'e>> {
        match target {
            Expr::Name(n, span) => {
                let sym = self.lookup(n, *span)?;
                if sym.constant {
                    return err(*span, format!("`{n}` is a constant"));
                }
                match sym.vty {
                    VarTy::Elem(t) => {
                        self.mark_assigned(n, &sym);
                        Ok(LTarget::Plain(sym.addr, t))
                    }
                    VarTy::Array { .. } => err(
                        *span,
                        format!("`{n}` is an array: assign elements, `{n}[i] := ...`"),
                    ),
                    VarTy::Fb(_) => err(*span, format!("`{n}` is a function block instance")),
                }
            }
            Expr::Index(base, index, span) => {
                let Expr::Name(n, nspan) = base.as_ref() else {
                    return err(*span, "only array variables can be indexed");
                };
                let sym = self.lookup(n, *nspan)?;
                if sym.constant {
                    return err(*span, format!("`{n}` is a constant"));
                }
                let VarTy::Array { elem, lo, len } = sym.vty else {
                    return err(*span, format!("`{n}` is not an array"));
                };
                self.mark_assigned(n, &sym);
                Ok(LTarget::Indexed {
                    base: sym.addr,
                    lo,
                    len,
                    elem,
                    index,
                })
            }
            Expr::Field(base, field, span) => {
                let (addr, ty, class) = self.field(base, field, *span)?;
                if class != FieldClass::Input {
                    return err(
                        *span,
                        format!("`{field}` is an output: only the function block writes it"),
                    );
                }
                Ok(LTarget::Plain(addr, ty))
            }
            _ => err(target.span(), "cannot assign to this"),
        }
    }

    fn assign(&mut self, target: &Expr, value: &Expr, span: Span) -> Result<()> {
        match self.lvalue(target)? {
            LTarget::Plain(addr, ty) => {
                self.expect_assignable(value, ty)?;
                self.emit(Op::Store(addr, ty));
                self.depth -= 1;
            }
            LTarget::Indexed {
                base,
                lo,
                len,
                elem,
                index,
            } => {
                let it = self.expr(index)?;
                if !it.is_int() {
                    return err(index.span(), "array indexes are integers");
                }
                self.expect_assignable(value, elem)?;
                self.emit(Op::StoreIdx {
                    base,
                    lo,
                    len,
                    ty: elem,
                });
                self.depth -= 2;
            }
        }
        let _ = span;
        Ok(())
    }

    /// `inst(IN := x, PT := T#5s, Q => y)`
    fn fb_call(&mut self, sym: &Sym, fb: FbRef, args: &[Arg], span: Span) -> Result<()> {
        let Addr::Rel(base) = sym.addr else {
            return err(span, "internal: function block outside a frame");
        };
        let mut outs: Vec<(Addr, Ty, &Arg)> = Vec::new();
        let mut inouts: Vec<(Addr, Ty, &Expr)> = Vec::new();
        let positional_names: Vec<String> = match fb {
            FbRef::Std(_) => Vec::new(),
            FbRef::User(i) => self.fb_layouts[i].inputs.clone(),
        };
        for (pos, arg) in args.iter().enumerate() {
            let name = match (&arg.name, fb) {
                (Some(n), _) => n.clone(),
                (None, FbRef::User(_)) => match positional_names.get(pos) {
                    Some(n) => n.clone(),
                    None => return err(arg.value.span(), "too many arguments"),
                },
                (None, FbRef::Std(s)) => {
                    return err(
                        arg.value.span(),
                        format!("name the arguments of {}, e.g. IN := ...", s.name()),
                    );
                }
            };
            let (addr, ty, class) = self.fb_field(fb, base, &name, arg.value.span())?;
            match (class, arg.output) {
                (FieldClass::Input, false) => {
                    self.expect_assignable(&arg.value, ty)?;
                    self.emit(Op::Store(addr, ty));
                    self.depth -= 1;
                }
                (FieldClass::Output, true) => {
                    if is_timer(fb) && name.eq_ignore_ascii_case("ET") {
                        self.block_events_et();
                    }
                    outs.push((addr, ty, arg));
                }
                (FieldClass::Internal, false) => {
                    // A user FB's VAR_IN_OUT: copy in now, copy out after the call.
                    self.expect_assignable(&arg.value, ty)?;
                    self.emit(Op::Store(addr, ty));
                    self.depth -= 1;
                    inouts.push((addr, ty, &arg.value));
                }
                (FieldClass::Input, true) => {
                    return err(arg.value.span(), format!("`{name}` is an input: use `:=`"));
                }
                (_, _) => {
                    return err(arg.value.span(), format!("`{name}` is an output: use `=>`"));
                }
            }
        }
        self.emit(match fb {
            FbRef::Std(s) => Op::CallStdFb(s, base),
            FbRef::User(i) => Op::CallFb(i as u32, base),
        });
        for (addr, ty, arg) in outs {
            if matches!(arg.value, Expr::Lit(..)) {
                continue;
            }
            self.emit(Op::Load(addr));
            if arg.negate {
                if ty != Ty::Bool {
                    return err(arg.value.span(), "NOT => needs a BOOL output");
                }
                self.emit(Op::Not);
            }
            self.depth += 1;
            self.store_to(&arg.value, ETy::T(ty))?;
        }
        for (addr, ty, target) in inouts {
            self.emit(Op::Load(addr));
            self.depth += 1;
            self.store_to(target, ETy::T(ty))?;
        }
        Ok(())
    }

    /// Store the value on top of the stack into `target`.
    fn store_to(&mut self, target: &Expr, vt: ETy) -> Result<()> {
        match self.lvalue(target)? {
            LTarget::Plain(addr, ty) => {
                if !vt.assignable_to(ty) {
                    return err(
                        target.span(),
                        format!("cannot assign {} to {ty}", vt.name()),
                    );
                }
                self.emit(Op::Store(addr, ty));
                self.depth -= 1;
                Ok(())
            }
            LTarget::Indexed { .. } => err(
                target.span(),
                "outputs cannot be written to array elements yet",
            ),
        }
    }

    /// A field of a function block instance: absolute-in-frame address, type and class.
    /// For user FBs, VAR_IN_OUT fields report [`FieldClass::Internal`].
    fn fb_field(
        &self,
        fb: FbRef,
        base: u32,
        name: &str,
        span: Span,
    ) -> Result<(Addr, Ty, FieldClass)> {
        match fb {
            FbRef::Std(s) => {
                for (i, f) in s.fields().iter().enumerate() {
                    if f.class != FieldClass::Internal && f.name.eq_ignore_ascii_case(name) {
                        return Ok((Addr::Rel(base + i as u32), f.ty, f.class));
                    }
                }
                let names = s
                    .fields()
                    .iter()
                    .filter(|f| f.class != FieldClass::Internal)
                    .map(|f| f.name)
                    .collect::<Vec<_>>()
                    .join(", ");
                err(
                    span,
                    format!("{} has no `{name}`; it has {names}", s.name()),
                )
            }
            FbRef::User(i) => {
                let layout = &self.fb_layouts[i];
                let Some(f) = layout.fields.get(&name.to_ascii_lowercase()) else {
                    return err(span, format!("{} has no `{name}`", layout.name));
                };
                let (Addr::Rel(off), VarTy::Elem(ty)) = (f.addr, &f.vty) else {
                    return err(span, format!("`{name}` cannot be accessed from outside"));
                };
                let class = match f.class {
                    VarClass::Input => FieldClass::Input,
                    VarClass::Output => FieldClass::Output,
                    VarClass::InOut => FieldClass::Internal,
                    _ => return err(span, format!("`{name}` is internal to {}", layout.name)),
                };
                Ok((Addr::Rel(base + off), *ty, class))
            }
        }
    }

    /// `inst.field` in an expression or assignment.
    fn field(&self, base: &Expr, field: &str, span: Span) -> Result<(Addr, Ty, FieldClass)> {
        let Expr::Name(n, nspan) = base else {
            return err(span, "only function block instances have fields");
        };
        let sym = self.lookup(n, *nspan)?;
        let (VarTy::Fb(fb), Addr::Rel(b)) = (&sym.vty, sym.addr) else {
            return err(span, format!("`{n}` is not a function block instance"));
        };
        let (addr, ty, class) = self.fb_field(*fb, b, field, span)?;
        Ok((
            addr,
            ty,
            if class == FieldClass::Internal {
                FieldClass::Output
            } else {
                class
            },
        ))
    }

    // --- expressions ---

    fn cond(&mut self, e: &Expr) -> Result<()> {
        let t = self.expr(e)?;
        if !t.is(Ty::Bool) {
            return err(
                e.span(),
                format!("a condition must be BOOL, found {}", t.name()),
            );
        }
        Ok(())
    }

    fn expect_assignable(&mut self, e: &Expr, ty: Ty) -> Result<()> {
        let t = self.expr(e)?;
        if !t.assignable_to(ty) {
            let hint = if t.is_num() && ty.is_num() {
                format!(" (convert explicitly, e.g. {}_TO_{ty})", t.concrete())
            } else {
                String::new()
            };
            return err(e.span(), format!("expected {ty}, found {}{hint}", t.name()));
        }
        Ok(())
    }

    fn expr(&mut self, e: &Expr) -> Result<ETy> {
        let t = self.expr_inner(e)?;
        self.depth += 1;
        Ok(t)
    }

    /// Compile an expression; pushes one value. (Depth is tracked by [`Self::expr`].)
    fn expr_inner(&mut self, e: &Expr) -> Result<ETy> {
        match e {
            Expr::Lit(l, span) => {
                let t = literal_ety(l, *span)?;
                let k = self.konst(literal_value(l));
                self.emit(Op::Const(k));
                Ok(t)
            }
            Expr::Name(n, span) => {
                let sym = self.lookup(n, *span)?;
                match sym.vty {
                    VarTy::Elem(t) => {
                        match sym.const_value {
                            Some(v) => {
                                let k = self.konst(v);
                                self.emit(Op::Const(k));
                            }
                            None => {
                                self.emit(Op::Load(sym.addr));
                            }
                        }
                        Ok(ETy::T(t))
                    }
                    VarTy::Array { .. } => {
                        err(*span, format!("`{n}` is an array: index it, `{n}[i]`"))
                    }
                    VarTy::Fb(_) => err(
                        *span,
                        format!("`{n}` is a function block: read an output, e.g. `{n}.Q`"),
                    ),
                }
            }
            Expr::Field(base, field, span) => {
                let (addr, ty, _) = self.field(base, field, *span)?;
                if field.eq_ignore_ascii_case("ET")
                    && let Expr::Name(n, nspan) = base.as_ref()
                    && let Ok(sym) = self.lookup(n, *nspan)
                    && let VarTy::Fb(fb) = sym.vty
                    && is_timer(fb)
                {
                    self.block_events_et();
                }
                self.emit(Op::Load(addr));
                Ok(ETy::T(ty))
            }
            Expr::Index(base, index, span) => {
                let Expr::Name(n, nspan) = base.as_ref() else {
                    return err(*span, "only array variables can be indexed");
                };
                let sym = self.lookup(n, *nspan)?;
                let VarTy::Array { elem, lo, len } = sym.vty else {
                    return err(*span, format!("`{n}` is not an array"));
                };
                let it = self.expr(index)?;
                self.depth -= 1;
                if !it.is_int() {
                    return err(index.span(), "array indexes are integers");
                }
                self.emit(Op::LoadIdx {
                    base: sym.addr,
                    lo,
                    len,
                });
                Ok(ETy::T(elem))
            }
            Expr::Unary(op, inner, span) => {
                let t = self.expr(inner)?;
                self.depth -= 1;
                match op {
                    UnOp::Neg if t.is_num() || t.is(Ty::Time) => {
                        self.emit(Op::Neg);
                        Ok(t)
                    }
                    UnOp::Not if t.is(Ty::Bool) => {
                        self.emit(Op::Not);
                        Ok(t)
                    }
                    UnOp::Not if matches!(t, ETy::T(b) if b.is_int()) => {
                        self.emit(Op::BitNot(t.concrete()));
                        Ok(t)
                    }
                    UnOp::Neg => err(*span, format!("cannot negate {}", t.name())),
                    UnOp::Not => err(
                        *span,
                        format!("NOT needs a BOOL or bit string, found {}", t.name()),
                    ),
                }
            }
            Expr::Binary(op, a, b, span) => {
                if matches!(
                    op,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                ) {
                    self.note_tod_wake(a, b);
                }
                let ta = self.expr(a)?;
                let tb = self.expr(b)?;
                self.depth -= 2;
                let t = binary_type(*op, ta, tb).ok_or_else(|| CompileError {
                    span: *span,
                    message: format!(
                        "`{}` cannot combine {} and {}",
                        op.symbol(),
                        ta.name(),
                        tb.name()
                    ),
                })?;
                if matches!(op, BinOp::Div | BinOp::Mod) && is_zero(b) {
                    return err(*span, "division by zero");
                }
                self.emit(Op::Bin(*op));
                Ok(t)
            }
            Expr::Call(name, args, span) => self.call(name, args, *span),
        }
    }

    /// Reading a timer's elapsed time makes the program depend on time between its timers'
    /// deadlines, so it cannot rest while a timer runs.
    fn block_events_et(&mut self) {
        self.event_blockers.push(format!(
            "line {}: reads a timer's elapsed time (ET), which changes on every scan",
            self.line
        ));
    }

    fn note_tod_wake(&mut self, a: &Expr, b: &Expr) {
        let is_now = |e: &Expr| matches!(e, Expr::Call(n, args, _) if n.eq_ignore_ascii_case("NOW_TOD") && args.is_empty());
        for (x, y) in [(a, b), (b, a)] {
            if is_now(x)
                && let Expr::Lit(Literal::Tod(t), _) = y
            {
                self.tod_wakes.push(*t);
                self.tod_fixed += 1;
            }
        }
    }

    /// A function call; pushes the result (depth is not adjusted here).
    fn call(&mut self, name: &str, args: &[Arg], span: Span) -> Result<ETy> {
        let key = name.to_ascii_lowercase();
        if let Some(p) = self.pous.get(&key) {
            return match p.kind {
                PouKind::Function(_) => self.user_call(&key, args, span),
                _ => err(
                    span,
                    format!("`{name}` is not a function; declare an instance to call it"),
                ),
            };
        }
        if self.kind == BodyKind::Function && key == self.fn_name {
            return err(
                span,
                "functions cannot call themselves (IEC 61131-3 forbids recursion)",
            );
        }
        for a in args {
            if a.output {
                return err(
                    a.value.span(),
                    "functions have no outputs to read with `=>`",
                );
            }
        }
        let mut types = Vec::with_capacity(args.len());
        for a in args {
            types.push(self.expr(&a.value)?);
        }
        self.depth -= args.len() as u32;
        let (f, ret) = std_fn(name, &types, span)?;
        if matches!(f, StdFn::NowTod | StdFn::Weekday) {
            self.uses_clock = true;
        }
        if f == StdFn::NowTod {
            self.tod_calls += 1;
            self.tod_line = self.line;
        }
        self.emit(Op::CallFn(f, args.len() as u8));
        Ok(ret)
    }

    fn user_call(&mut self, key: &str, args: &[Arg], span: Span) -> Result<ETy> {
        if self.kind == BodyKind::Function && key == self.fn_name {
            return err(
                span,
                "functions cannot call themselves (IEC 61131-3 forbids recursion)",
            );
        }
        let idx = self.function(key, span)?;
        let inputs = self.fn_inputs[idx].clone();
        let mut given = vec![false; inputs.len()];
        for (pos, arg) in args.iter().enumerate() {
            if arg.output {
                return err(
                    arg.value.span(),
                    "functions have no outputs to read with `=>`",
                );
            }
            let i = match &arg.name {
                Some(n) => match inputs.iter().position(|(k, ..)| k.eq_ignore_ascii_case(n)) {
                    Some(i) => i,
                    None => return err(arg.value.span(), format!("no input `{n}`")),
                },
                None if pos < inputs.len() => pos,
                None => return err(arg.value.span(), "too many arguments"),
            };
            let (_, ty, _, slot) = &inputs[i];
            self.expect_assignable(&arg.value, *ty)?;
            self.emit(Op::Store(Addr::Abs(*slot), *ty));
            self.depth -= 1;
            given[i] = true;
        }
        // Inputs not given take their initial value on every call.
        for (i, (_, ty, init, slot)) in inputs.iter().enumerate() {
            if !given[i] {
                let k = self.konst(init.clone());
                self.emit(Op::Const(k));
                self.emit(Op::Store(Addr::Abs(*slot), *ty));
            }
        }
        self.emit(Op::CallUserFn(idx as u32));
        let ret = self.functions[idx].ret;
        self.emit(Op::Load(Addr::Abs(ret)));
        Ok(ETy::T(self.fn_ret[idx]))
    }
}

fn is_zero(e: &Expr) -> bool {
    matches!(e, Expr::Lit(Literal::Int(0, _), _))
        || matches!(e, Expr::Lit(Literal::Real(r, _), _) if *r == 0.0)
}

/// The result type of a binary operator.
fn binary_type(op: BinOp, a: ETy, b: ETy) -> Option<ETy> {
    use BinOp::*;
    let time = |t: ETy| t.is(Ty::Time);
    let tod = |t: ETy| t.is(Ty::Tod);
    match op {
        And | Or | Xor => {
            if a.is(Ty::Bool) && b.is(Ty::Bool) {
                Some(a)
            } else if a.is_int() && b.is_int() {
                ETy::common(a, b)
            } else {
                None
            }
        }
        Eq | Ne | Lt | Le | Gt | Ge => {
            let same = a == b && matches!(a, ETy::T(_));
            if same || ETy::common(a, b).is_some_and(|c| c.is_num()) {
                Some(ETy::T(Ty::Bool))
            } else {
                None
            }
        }
        Add => match () {
            _ if time(a) && time(b) => Some(a),
            _ if tod(a) && time(b) => Some(a),
            _ if a.is_num() && b.is_num() => ETy::common(a, b),
            _ => None,
        },
        Sub => match () {
            _ if time(a) && time(b) => Some(a),
            _ if tod(a) && time(b) => Some(a),
            _ if tod(a) && tod(b) => Some(ETy::T(Ty::Time)),
            _ if a.is_num() && b.is_num() => ETy::common(a, b),
            _ => None,
        },
        Mul => match () {
            _ if time(a) && b.is_num() => Some(a),
            _ if a.is_num() && time(b) => Some(b),
            _ if a.is_num() && b.is_num() => ETy::common(a, b),
            _ => None,
        },
        Div => match () {
            _ if time(a) && b.is_num() => Some(a),
            _ if a.is_num() && b.is_num() => ETy::common(a, b),
            _ => None,
        },
        Mod if a.is_int() && b.is_int() => ETy::common(a, b),
        Mod => None,
        Pow if a.is_num() && b.is_num() => Some(match a {
            ETy::T(t) if t.is_real() => a,
            _ => ETy::T(Ty::LReal),
        }),
        Pow => None,
    }
}

/// Resolve a standard function by name and argument types.
fn std_fn(name: &str, args: &[ETy], span: Span) -> Result<(StdFn, ETy)> {
    let upper = name.to_ascii_uppercase();
    let n = args.len();
    let arity = |want: usize| -> Result<()> {
        if n == want {
            Ok(())
        } else {
            err(
                span,
                format!(
                    "{upper} takes {want} argument{}, not {n}",
                    if want == 1 { "" } else { "s" }
                ),
            )
        }
    };
    let num = |i: usize| -> Result<ETy> {
        if args[i].is_num() {
            Ok(args[i])
        } else {
            err(
                span,
                format!("{upper} needs a number, found {}", args[i].name()),
            )
        }
    };
    let string = |i: usize| -> Result<()> {
        if args[i].is(Ty::String) {
            Ok(())
        } else {
            err(
                span,
                format!("{upper} needs a STRING, found {}", args[i].name()),
            )
        }
    };
    let int = |i: usize| -> Result<()> {
        if args[i].is_int() {
            Ok(())
        } else {
            err(
                span,
                format!("{upper} needs an integer, found {}", args[i].name()),
            )
        }
    };
    let real_of = |t: ETy| match t {
        ETy::T(t) if t.is_real() => ETy::T(t),
        ETy::RealLit => ETy::RealLit,
        _ => ETy::T(Ty::LReal),
    };
    let common_all = |from: usize| -> Result<ETy> {
        let mut t = args[from];
        for a in &args[from + 1..] {
            t = match ETy::common(t, *a) {
                Some(c) => c,
                None if t == *a => t,
                None => {
                    return err(
                        span,
                        format!("{upper}: {} and {} do not mix", t.name(), a.name()),
                    );
                }
            };
        }
        Ok(t)
    };
    let math = |f: StdFn| -> Result<(StdFn, ETy)> {
        arity(1)?;
        Ok((f, real_of(num(0)?)))
    };
    Ok(match upper.as_str() {
        "ABS" => {
            arity(1)?;
            (StdFn::Abs, num(0)?)
        }
        "SQRT" => math(StdFn::Sqrt)?,
        "LN" => math(StdFn::Ln)?,
        "LOG" => math(StdFn::Log)?,
        "EXP" => math(StdFn::Exp)?,
        "SIN" => math(StdFn::Sin)?,
        "COS" => math(StdFn::Cos)?,
        "TAN" => math(StdFn::Tan)?,
        "ASIN" => math(StdFn::Asin)?,
        "ACOS" => math(StdFn::Acos)?,
        "ATAN" => math(StdFn::Atan)?,
        "EXPT" => {
            arity(2)?;
            num(1)?;
            (StdFn::Expt, real_of(num(0)?))
        }
        "TRUNC" => {
            arity(1)?;
            num(0)?;
            (StdFn::Trunc, ETy::T(Ty::DInt))
        }
        "MAX" | "MIN" if n >= 2 => {
            let t = common_all(0)?;
            (
                if upper == "MAX" {
                    StdFn::Max
                } else {
                    StdFn::Min
                },
                t,
            )
        }
        "MAX" | "MIN" => return err(span, format!("{upper} takes at least 2 arguments")),
        "LIMIT" => {
            arity(3)?;
            (StdFn::Limit, common_all(0)?)
        }
        "SEL" => {
            arity(3)?;
            if !args[0].is(Ty::Bool) {
                return err(span, "SEL's first argument (G) is BOOL");
            }
            (StdFn::Sel, common_all(1)?)
        }
        "MUX" if n >= 2 => {
            int(0)?;
            (StdFn::Mux, common_all(1)?)
        }
        "MUX" => return err(span, "MUX takes K and at least one input"),
        "SHL" | "SHR" | "ROL" | "ROR" => {
            arity(2)?;
            int(0)?;
            int(1)?;
            let t = args[0].concrete();
            let f = match upper.as_str() {
                "SHL" => StdFn::Shl(t),
                "SHR" => StdFn::Shr(t),
                "ROL" => StdFn::Rol(t),
                _ => StdFn::Ror(t),
            };
            (f, args[0])
        }
        "LEN" => {
            arity(1)?;
            string(0)?;
            (StdFn::Len, ETy::T(Ty::Int))
        }
        "LEFT" | "RIGHT" => {
            arity(2)?;
            string(0)?;
            int(1)?;
            (
                if upper == "LEFT" {
                    StdFn::Left
                } else {
                    StdFn::Right
                },
                ETy::T(Ty::String),
            )
        }
        "MID" => {
            arity(3)?;
            string(0)?;
            int(1)?;
            int(2)?;
            (StdFn::Mid, ETy::T(Ty::String))
        }
        "CONCAT" if n >= 1 => {
            for i in 0..n {
                string(i)?;
            }
            (StdFn::Concat, ETy::T(Ty::String))
        }
        "INSERT" => {
            arity(3)?;
            string(0)?;
            string(1)?;
            int(2)?;
            (StdFn::Insert, ETy::T(Ty::String))
        }
        "DELETE" => {
            arity(3)?;
            string(0)?;
            int(1)?;
            int(2)?;
            (StdFn::Delete, ETy::T(Ty::String))
        }
        "REPLACE" => {
            arity(4)?;
            string(0)?;
            string(1)?;
            int(2)?;
            int(3)?;
            (StdFn::Replace, ETy::T(Ty::String))
        }
        "FIND" => {
            arity(2)?;
            string(0)?;
            string(1)?;
            (StdFn::Find, ETy::T(Ty::Int))
        }
        "NOW_TOD" => {
            arity(0)?;
            (StdFn::NowTod, ETy::T(Ty::Tod))
        }
        "WEEKDAY" => {
            arity(0)?;
            (StdFn::Weekday, ETy::T(Ty::Int))
        }
        "CALL_SERVICE" => {
            if !(2..=3).contains(&n) {
                return err(span, "CALL_SERVICE(service, entity_id [, json_data])");
            }
            for i in 0..n {
                string(i)?;
            }
            (StdFn::CallService, ETy::T(Ty::Bool))
        }
        "NOTIFY" => {
            arity(2)?;
            string(0)?;
            string(1)?;
            (StdFn::Notify, ETy::T(Ty::Bool))
        }
        _ => {
            // X_TO_Y and TO_Y conversions.
            let (from, to) = match upper.split_once("_TO_") {
                Some((f, t)) => (Ty::parse(f), Ty::parse(t)),
                None => match upper.strip_prefix("TO_") {
                    Some(t) => (None, Ty::parse(t)),
                    None => (None, None),
                },
            };
            let Some(to) = to else {
                return err(span, format!("unknown function `{name}`"));
            };
            arity(1)?;
            let actual = args[0].concrete();
            if let Some(f) = from
                && !args[0].assignable_to(f)
                && args[0] != ETy::T(f)
            {
                return err(
                    span,
                    format!("{upper} converts from {f}, found {}", args[0].name()),
                );
            }
            (StdFn::Conv(from.unwrap_or(actual), to), ETy::T(to))
        }
    })
}

/// ", did you mean `x`?" for the closest candidate, if one is close.
pub fn suggest<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> String {
    let lower = name.to_ascii_lowercase();
    let best = candidates
        .map(|c| (edit_distance(&lower, &c.to_ascii_lowercase()), c))
        .filter(|(d, c)| *d <= 2.max(c.len() / 3))
        .min_by_key(|(d, _)| *d);
    match best {
        Some((_, c)) => format!(", did you mean `{c}`?"),
        None => String::new(),
    }
}

pub fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// TON, TOF and TP: their elapsed time `ET` changes on every scan while they run.
fn is_timer(fb: FbRef) -> bool {
    matches!(fb, FbRef::Std(StdFb::Ton | StdFb::Tof | StdFb::Tp))
}
