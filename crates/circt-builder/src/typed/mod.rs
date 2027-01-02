//! Version 2 is an ordered, typed hardware graph. Each item names its
//! predecessors by module-local index. Connections are kept in program
//! order so FIRRTL can infer widths, reset kinds and last-connect priority.
//! There are no caller-supplied FIRRTL expressions or pass pipelines.
mod batch;
mod emit;
mod extensions;
mod infer;
mod presets;
mod properties;
mod types;

use crate::{common::Result, Emission, Id, Origin};
pub use batch::{build, build_bytes};
use extensions::EmittedAnnotation;
pub use extensions::{
    Annotation, Domain, External, Layer, LayerStyle, Parameter, TestKind, TestMarker, TestParam,
};
use indexmap::{IndexMap, IndexSet};
pub use properties::{Metadata, Property, PropertyAssertion, PropertyOp};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
pub use types::{Field, Type};

pub const FORMAT: &str = "circt.construction.v2";
pub const FIRRTL_VERSION: &str = "7.0.0";

fn image_cell(name: &str, index: usize) -> String {
    format!("_circt_init_{name}_{index}")
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Circuit {
    pub format: String,
    pub top: String,
    pub modules: Vec<Module>,
    #[serde(default)]
    pub layers: Vec<Layer>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Module {
    pub name: String,
    pub loc: Option<Origin>,
    pub items: Vec<Item>,
    pub external: Option<External>,
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub tests: Vec<TestMarker>,
    #[serde(default)]
    pub objects: Vec<Metadata>,
    #[serde(default)]
    pub property_assertions: Vec<PropertyAssertion>,
    #[serde(default)]
    pub domains: Vec<Domain>,
    #[serde(default)]
    pub annotations: Vec<Annotation>,
    #[serde(default)]
    pub body: Vec<Statement>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Item {
    pub loc: Option<Origin>,
    #[serde(flatten)]
    pub operation: Operation,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadUnderWrite {
    #[default]
    Undefined,
    Old,
    New,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Choice {
        name: String,
        module: String,
        option: String,
        choices: IndexMap<String, String>,
    },
    Intrinsic {
        name: String,
        #[serde(default)]
        args: Vec<Id>,
        #[serde(default)]
        parameters: IndexMap<String, Parameter>,
        r#type: Option<Type>,
    },
    Probe {
        arg: Id,
        #[serde(default)]
        writable: bool,
    },
    ReadProbe {
        arg: Id,
    },
    DomainCast {
        arg: Id,
        domains: Vec<String>,
    },
    Contract {
        name: String,
        arg: Id,
        items: Vec<Item>,
    },
    Memory {
        name: String,
        r#type: Type,
        depth: u32,
        #[serde(default)]
        sync: bool,
        #[serde(default)]
        read_under_write: ReadUnderWrite,
        #[serde(skip_serializing_if = "Option::is_none")]
        initial: Option<Vec<String>>,
    },
    Read {
        memory: Id,
        addr: Id,
        enable: Id,
        clock: Id,
    },
    Write {
        memory: Id,
        addr: Id,
        enable: Id,
        clock: Id,
        data: Id,
    },
    Input {
        name: String,
        r#type: Type,
    },
    Output {
        name: String,
        r#type: Type,
    },
    Wire {
        name: String,
        r#type: Type,
    },
    Reg {
        name: String,
        r#type: Type,
        clock: Id,
        reset: Option<Id>,
        init: Option<Id>,
        #[serde(skip_serializing_if = "Option::is_none")]
        preset: Option<Vec<String>>,
    },
    Instance {
        name: String,
        module: String,
        /// Optional assertions on an already elaborated imported dependency.
        #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
        parameters: IndexMap<String, String>,
    },
    Literal {
        r#type: Type,
        value: String,
    },
    Field {
        arg: Id,
        name: String,
    },
    At {
        arg: Id,
        index: u32,
    },
    Index {
        arg: Id,
        by: Id,
    },
    Node {
        name: String,
        arg: Id,
    },
    Prim {
        name: String,
        args: Vec<Id>,
        #[serde(default)]
        params: Vec<u32>,
        #[serde(default)]
        signed: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Statement {
    pub loc: Option<Origin>,
    #[serde(flatten)]
    pub action: Action,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Layer {
        name: String,
        body: Vec<Statement>,
    },
    Attach {
        args: Vec<Id>,
    },
    Define {
        dst: Id,
        src: Id,
    },
    Force {
        probe: Id,
        value: Id,
        clock: Option<Id>,
        enable: Option<Id>,
    },
    Release {
        probe: Id,
        clock: Option<Id>,
        enable: Option<Id>,
    },
    Verify {
        kind: Check,
        name: String,
        clock: Id,
        enable: Id,
        predicate: Option<Id>,
        #[serde(default)]
        message: String,
        file: Option<String>,
        #[serde(default)]
        file_args: Vec<Id>,
        #[serde(default)]
        args: Vec<Id>,
        #[serde(default)]
        code: u8,
    },
    Connect {
        dst: Id,
        src: Id,
    },
    Invalidate {
        dst: Id,
    },
    When {
        cond: Id,
        then: Vec<Statement>,
        #[serde(default)]
        otherwise: Vec<Statement>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    Assert,
    Assume,
    Cover,
    Printf,
    Flush,
    Stop,
}

fn quoted(text: &str) -> Result<String> {
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("Invalid control character in FIRRTL string".into());
    }
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
    ))
}

fn ident(name: &str) -> Result<&str> {
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
    {
        return Err(format!("Invalid typed identifier {name:?}"));
    }
    Ok(name)
}

// FIRRTL permits more names in selectors than in declarations. Always
// escape a digit-leading field or the flip keyword, on both sides of a dot.
pub(crate) fn field_name(name: &str) -> Result<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
    {
        return Err(format!("Invalid FIRRTL bundle field {name:?}"));
    }
    if name == "flip" || name.starts_with(|c: char| c.is_ascii_digit() || c == '$') {
        Ok(format!("`{name}`"))
    } else {
        Ok(name.to_string())
    }
}

pub(crate) fn valid_origin((path, line): &Origin) -> bool {
    *line != 0
        && !path.is_empty()
        && !path
            .chars()
            .any(|c| c.is_control() || matches!(c, '[' | ']' | '\\'))
}

fn location(files: &mut IndexSet<String>, loc: &Option<Origin>) -> Result<String> {
    let Some(origin @ (path, line)) = loc else {
        return Ok(String::new());
    };
    if !valid_origin(origin) {
        return Err(format!("Invalid source location {path:?}:{line}"));
    }
    files.insert(path.clone());
    Ok(format!(" @[{path} {line}:1]"))
}

pub(crate) fn header(top: &str, annotations: &[impl Serialize]) -> Result<String> {
    let mut out = format!("FIRRTL version {FIRRTL_VERSION}\ncircuit {}:", ident(top)?);
    if !annotations.is_empty() {
        out.push_str(" %[");
        out.push_str(&serde_json::to_string(annotations).map_err(|e| e.to_string())?);
        out.push(']');
    }
    out.push('\n');
    Ok(out)
}

#[derive(PartialEq)]
enum MemoryAccess {
    ReadOnly,
    Writable,
}

impl Module {
    // A read can precede the first write. Both the FIRRTL declaration and
    // its annotations need to know which banks have a writer ahead of time.
    fn memory_access(&self) -> HashMap<Id, MemoryAccess> {
        let mut access = HashMap::new();
        for item in &self.items {
            match item.operation {
                Operation::Write { memory, .. } => {
                    access.insert(memory, MemoryAccess::Writable);
                }
                Operation::Read { memory, .. } => {
                    access.entry(memory).or_insert(MemoryAccess::ReadOnly);
                }
                _ => (),
            }
        }
        access
    }

    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Return a stable module-local ID. Every operand must precede this item.
    pub fn item(&mut self, operation: Operation) -> Id {
        let id = self.items.len();
        self.items.push(Item {
            operation,
            loc: None,
        });
        id
    }

    /// Append a connection in FIRRTL last-connect order.
    pub fn connect(&mut self, dst: Id, src: Id) {
        self.body.push(Statement {
            action: Action::Connect { dst, src },
            loc: None,
        });
    }
}

/// Complete circuits and bounded batches consume exactly the same items.
/// Child interfaces survive between modules. The module-local value arena
/// can be discarded immediately after emission.
struct Compilation<'a> {
    top: &'a str,
    names: HashSet<String>,
    interfaces: IndexMap<String, Type>,
    body: String,
    annotations: Vec<EmittedAnnotation>,
    files: IndexSet<String>,
    latches: Vec<String>,
}

impl<'a> Compilation<'a> {
    fn new(top: &'a str) -> Result<Self> {
        ident(top)?;
        Ok(Self {
            top,
            names: HashSet::new(),
            interfaces: IndexMap::new(),
            body: String::new(),
            annotations: Vec::new(),
            files: IndexSet::new(),
            latches: Vec::new(),
        })
    }

    fn module(&mut self, module: &mut Module) -> Result<()> {
        let name = ident(&module.name)?;
        if self.names.contains(name) {
            return Err(format!("Duplicate module {name}"));
        }
        if !self.body.is_empty() {
            self.body.push('\n');
        }
        let access = module.memory_access();
        module.emit_annotations(self.top, &mut self.annotations, &mut self.latches, &access)?;
        module.resolve_properties(self.top)?;
        module.infer(
            &mut self.interfaces,
            module.public || module.name == self.top,
        )?;
        module
            .emit(
                self.top,
                &self.names,
                &self.interfaces,
                &mut self.body,
                &mut self.files,
                access,
            )
            .map_err(|e| format!("{}: {e}", module.name))?;
        self.names.insert(module.name.clone());
        Ok(())
    }
}

impl Circuit {
    pub fn new(top: impl Into<String>, modules: Vec<Module>) -> Self {
        Self {
            format: FORMAT.into(),
            top: top.into(),
            modules,
            layers: vec![],
        }
    }

    pub fn emit(mut self) -> Result<Emission> {
        check_format(&self.format)?;
        let mut compilation = Compilation::new(&self.top)?;
        for module in &mut self.modules {
            compilation.module(module)?;
        }
        if !compilation.names.contains(&self.top) {
            return Err(format!("Unknown top {}", self.top));
        }
        let mut firrtl = self.preamble(&compilation.names, &compilation.annotations)?;
        firrtl.push_str(&compilation.body);
        for module in &self.modules {
            for test in &module.tests {
                test.emit(
                    &module.name,
                    &mut compilation.names,
                    &mut firrtl,
                    &mut compilation.files,
                )?;
            }
        }
        Ok(Emission {
            firrtl,
            files: compilation.files.into_iter().collect(),
            latches: compilation.latches,
        })
    }
}

fn check_format(format: &str) -> Result<()> {
    if format != FORMAT {
        return Err(format!(
            "Unknown construction format {format:?}, expected {FORMAT}"
        ));
    }
    Ok(())
}
