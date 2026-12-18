//! What rule compilers know about the home: its entities, for resolving names like
//! "hallway light" to `light.hallway`.

/// One entity as a rule compiler sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorldEntity {
    pub entity_id: String,
    /// `friendly_name`.
    pub name: Option<String>,
    pub device_class: Option<String>,
    pub state: String,
    /// The name of the area the entity (or its device) is in, so "kitchen light" finds the
    /// light in the Kitchen whatever it is called.
    pub area: Option<String>,
}

impl WorldEntity {
    pub fn domain(&self) -> &str {
        self.entity_id.split('.').next().unwrap_or_default()
    }
}

/// A snapshot of the home's entities.
#[derive(Clone, Debug, Default)]
pub struct World {
    pub entities: Vec<WorldEntity>,
}

/// A source language the rules engine can load: Structured Text (built in) or the rules DSL.
pub trait SourceCompiler: Send + Sync {
    /// File extensions this compiler reads, without the dot.
    fn extensions(&self) -> &[&str];
    /// Compile a file. Also returns the generated Structured Text when the language is
    /// translated to it, for display.
    fn compile(
        &self,
        src: &str,
        world: &World,
        opts: &crate::Options,
    ) -> Result<(crate::code::CompiledUnit, Option<String>), crate::SourceError>;
}

/// The built-in Structured Text compiler (`.st` files).
pub struct StCompiler;

impl SourceCompiler for StCompiler {
    fn extensions(&self) -> &[&str] {
        &["st"]
    }

    fn compile(
        &self,
        src: &str,
        _world: &World,
        opts: &crate::Options,
    ) -> Result<(crate::code::CompiledUnit, Option<String>), crate::SourceError> {
        Ok((crate::compile_st(src, opts)?, None))
    }
}
