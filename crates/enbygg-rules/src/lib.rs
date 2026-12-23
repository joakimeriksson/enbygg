//! The enbygg rules engine.
//!
//! One execution engine runs IEC 61131-3 programs. Structured Text is parsed directly
//! ([`st`]); the rules DSL (`enbygg-rules-dsl`) translates each rule into the same syntax tree
//! ([`ast`]). The compiler ([`compile`]) type-checks the tree into bytecode ([`code`]) for a
//! small VM ([`vm`]), and the [`engine`] schedules program instances by task with PLC cycle
//! semantics.

pub mod ast;
pub mod code;
pub mod compile;
pub mod engine;
#[cfg(feature = "server")]
pub mod runner;
pub mod sim;
pub mod st;
pub mod value;
pub mod vm;
pub mod world;

pub use compile::{CompileError, Options};
pub use engine::{Command, Engine, EntityValue, Status};
#[cfg(feature = "server")]
pub use runner::RulesConfig;
pub use vm::{ServiceRequest, WallClock};
pub use world::{Compiled, SourceCompiler, StCompiler, World, WorldEntity};

/// An error in a source file, with its position.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceError {
    pub line: u32,
    pub col: u32,
    pub message: String,
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "line {}, column {}: {}",
            self.line, self.col, self.message
        )
    }
}

impl From<st::ParseError> for SourceError {
    fn from(e: st::ParseError) -> Self {
        Self {
            line: e.span.line,
            col: e.span.col,
            message: e.message,
        }
    }
}

impl From<CompileError> for SourceError {
    fn from(e: CompileError) -> Self {
        Self {
            line: e.span.line,
            col: e.span.col,
            message: e.message,
        }
    }
}

/// The PLC node a Structured Text file is for, from `{node 'Pump house'}` before its PROGRAM;
/// `None` for a program that runs in enbygg itself.
pub fn node_target(src: &str) -> Option<String> {
    st::parse(src).ok()?.pous.iter().find_map(|p| {
        p.pragmas
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case("node"))
            .and_then(|g| g.first())
    })
}

/// Parse and compile Structured Text.
pub fn compile_st(src: &str, opts: &Options) -> Result<code::CompiledUnit, SourceError> {
    let unit = st::parse(src)?;
    Ok(compile::compile(&unit, opts)?)
}
