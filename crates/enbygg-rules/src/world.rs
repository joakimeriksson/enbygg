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
    /// A select's options (its `options` attribute), so rules can check and spell them.
    pub options: Vec<String>,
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

/// A compiled file.
pub struct Compiled {
    pub unit: crate::code::CompiledUnit,
    /// The generated Structured Text, when the language is translated to it, for display.
    pub structured_text: Option<String>,
    /// Parts left out because of a problem, while the rest runs: rules in a `.rules` file.
    pub skipped: Vec<crate::SourceError>,
}

/// A source language the rules engine can load: Structured Text (built in) or the rules DSL.
pub trait SourceCompiler: Send + Sync {
    /// File extensions this compiler reads, without the dot.
    fn extensions(&self) -> &[&str];
    /// Compile a file. Fails when nothing in it can run.
    fn compile(
        &self,
        src: &str,
        world: &World,
        opts: &crate::Options,
    ) -> Result<Compiled, crate::SourceError>;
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
    ) -> Result<Compiled, crate::SourceError> {
        Ok(Compiled {
            unit: crate::compile_st(src, opts)?,
            structured_text: None,
            skipped: Vec::new(),
        })
    }
}
