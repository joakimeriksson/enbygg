//! The syntax tree of IEC 61131-3 Structured Text. Every rule front end produces this tree:
//! the ST parser directly, and the rules DSL by translating each rule into a `PROGRAM`.

use std::fmt;

/// A position in the source, 1-based.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub line: u32,
    pub col: u32,
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.col)
    }
}

/// A compilation unit: one source file.
#[derive(Clone, Debug, Default)]
pub struct Unit {
    pub pous: Vec<Pou>,
    /// Global variables declared at the top level (`VAR_GLOBAL ... END_VAR`), a common vendor
    /// extension, plus those of the configuration and its resources.
    pub globals: Vec<VarBlock>,
    pub config: Option<Configuration>,
}

/// A program organisation unit.
#[derive(Clone, Debug)]
pub struct Pou {
    pub name: String,
    pub kind: PouKind,
    pub vars: Vec<VarBlock>,
    pub body: Vec<Stmt>,
    pub span: Span,
    /// Pragmas before the POU, e.g. `{title 'Hallway light'}`.
    pub pragmas: Vec<Pragma>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PouKind {
    Program,
    FunctionBlock,
    Function(TypeRef),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarClass {
    Input,
    Output,
    InOut,
    Local,
    Temp,
    External,
    Global,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Retain {
    #[default]
    Unspecified,
    Retain,
    NonRetain,
}

#[derive(Clone, Debug)]
pub struct VarBlock {
    pub class: VarClass,
    pub retain: Retain,
    pub constant: bool,
    pub vars: Vec<VarDecl>,
}

#[derive(Clone, Debug)]
pub struct VarDecl {
    pub name: String,
    pub ty: TypeRef,
    pub init: Option<Expr>,
    pub pragmas: Vec<Pragma>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TypeRef {
    /// An elementary type or a function block type, by name.
    Named(String),
    Array {
        lo: i64,
        hi: i64,
        elem: Box<TypeRef>,
    },
}

impl fmt::Display for TypeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TypeRef::Named(n) => f.write_str(n),
            TypeRef::Array { lo, hi, elem } => write!(f, "ARRAY[{lo}..{hi}] OF {elem}"),
        }
    }
}

/// A pragma, `{name arg arg key := value}`: enbygg uses them to bind variables to entities.
#[derive(Clone, Debug, PartialEq)]
pub struct Pragma {
    pub name: String,
    pub args: Vec<PragmaArg>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PragmaArg {
    Value(Literal),
    Named(String, Literal),
}

impl Pragma {
    /// The first positional argument as text.
    pub fn first(&self) -> Option<String> {
        self.args.iter().find_map(|a| match a {
            PragmaArg::Value(l) => Some(l.as_text()),
            PragmaArg::Named(..) => None,
        })
    }

    pub fn named(&self) -> impl Iterator<Item = (&str, &Literal)> {
        self.args.iter().filter_map(|a| match a {
            PragmaArg::Named(k, v) => Some((k.as_str(), v)),
            PragmaArg::Value(_) => None,
        })
    }
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Assign {
        target: Expr,
        value: Expr,
        span: Span,
    },
    /// A function block or function call as a statement: `t(IN := x, PT := T#5s);`
    Call {
        target: Expr,
        args: Vec<Arg>,
        span: Span,
    },
    If {
        branches: Vec<(Expr, Vec<Stmt>)>,
        otherwise: Vec<Stmt>,
        span: Span,
    },
    Case {
        selector: Expr,
        arms: Vec<(Vec<CaseLabel>, Vec<Stmt>)>,
        otherwise: Vec<Stmt>,
        span: Span,
    },
    For {
        var: String,
        from: Expr,
        to: Expr,
        by: Option<Expr>,
        body: Vec<Stmt>,
        span: Span,
    },
    While {
        cond: Expr,
        body: Vec<Stmt>,
        span: Span,
    },
    Repeat {
        body: Vec<Stmt>,
        until: Expr,
        span: Span,
    },
    Exit(Span),
    Continue(Span),
    Return(Span),
}

#[derive(Clone, Debug)]
pub enum CaseLabel {
    Value(Expr),
    Range(Expr, Expr),
}

#[derive(Clone, Debug)]
pub struct Arg {
    /// `name :=` or `name =>`; positional when `None`.
    pub name: Option<String>,
    pub value: Expr,
    /// `=>`: an output assignment, `value` is the target.
    pub output: bool,
    /// `NOT name =>`: the inverted output.
    pub negate: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Or,
    Xor,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Or => "OR",
            BinOp::Xor => "XOR",
            BinOp::And => "AND",
            BinOp::Eq => "=",
            BinOp::Ne => "<>",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Mod => "MOD",
            BinOp::Pow => "**",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Bool(bool),
    /// An integer, with its type if written as a typed literal (`INT#5`).
    Int(i64, Option<String>),
    Real(f64, Option<String>),
    /// Microseconds.
    Time(i64),
    /// Microseconds since midnight.
    Tod(i64),
    Str(String),
}

impl Literal {
    pub fn as_text(&self) -> String {
        match self {
            Literal::Str(s) => s.clone(),
            Literal::Bool(b) => b.to_string(),
            Literal::Int(i, _) => i.to_string(),
            Literal::Real(r, _) => r.to_string(),
            Literal::Time(t) => crate::value::format_time(*t),
            Literal::Tod(t) => crate::value::format_tod(*t),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Expr {
    Lit(Literal, Span),
    /// A variable, `a`.
    Name(String, Span),
    /// `a.b`: a function block instance's input or output.
    Field(Box<Expr>, String, Span),
    /// `a[i]`
    Index(Box<Expr>, Box<Expr>, Span),
    Unary(UnOp, Box<Expr>, Span),
    Binary(BinOp, Box<Expr>, Box<Expr>, Span),
    /// A function call in an expression: `MAX(a, b)`.
    Call(String, Vec<Arg>, Span),
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Expr::Lit(_, s)
            | Expr::Name(_, s)
            | Expr::Field(_, _, s)
            | Expr::Index(_, _, s)
            | Expr::Unary(_, _, s)
            | Expr::Binary(_, _, _, s)
            | Expr::Call(_, _, s) => *s,
        }
    }
}

/// `CONFIGURATION ... END_CONFIGURATION`: resources, tasks and program instances.
#[derive(Clone, Debug, Default)]
pub struct Configuration {
    pub name: String,
    pub tasks: Vec<TaskDecl>,
    pub programs: Vec<ProgramInstance>,
}

/// `TASK name (INTERVAL := T#100ms, PRIORITY := 1);` or `(SINGLE := trigger, ...)`.
#[derive(Clone, Debug)]
pub struct TaskDecl {
    pub name: String,
    pub interval: Option<Expr>,
    pub single: Option<Expr>,
    pub priority: Option<Expr>,
    pub span: Span,
}

/// `PROGRAM instance WITH task : Type;`
#[derive(Clone, Debug)]
pub struct ProgramInstance {
    pub name: String,
    pub task: Option<String>,
    pub ty: String,
    pub span: Span,
}
