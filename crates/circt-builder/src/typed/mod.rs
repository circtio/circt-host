//! Version 2 is an ordered, typed hardware graph. Each item names its
//! predecessors by module-local index. Connections are kept in program
//! order so FIRRTL can infer widths, reset kinds and last-connect priority.
//! There are no caller-supplied FIRRTL expressions or pass pipelines.
mod emit;
mod infer;
mod types;

use crate::{emit::Result, Emission, Id, Origin};
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
pub use types::{Field, Type};

pub const FORMAT: &str = "circt.construction.v2";
pub const FIRRTL_VERSION: &str = "7.0.0";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Circuit {
    pub format: String,
    pub top: String,
    pub modules: Vec<Module>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Module {
    pub name: String,
    pub loc: Option<Origin>,
    pub items: Vec<Item>,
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
    Memory {
        name: String,
        r#type: Type,
        depth: u32,
        #[serde(default)]
        sync: bool,
        #[serde(default)]
        read_under_write: ReadUnderWrite,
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
    },
    Instance {
        name: String,
        module: String,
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

fn ident(name: &str) -> Result<&str> {
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(format!("Invalid typed identifier {name:?}"));
    }
    Ok(name)
}

fn location(files: &mut IndexSet<String>, loc: &Option<Origin>) -> Result<String> {
    let Some((path, line)) = loc else {
        return Ok(String::new());
    };
    if *line == 0
        || path.is_empty()
        || path
            .chars()
            .any(|c| c.is_control() || matches!(c, '[' | ']' | '\\'))
    {
        return Err(format!("Invalid source location {path:?}:{line}"));
    }
    files.insert(path.clone());
    Ok(format!(" @[{path} {line}:1]"))
}

impl Circuit {
    pub fn emit(mut self) -> Result<Emission> {
        if self.format != FORMAT {
            return Err(format!("Unknown construction format {:?}", self.format));
        }
        let mut names = HashSet::new();
        for module in &self.modules {
            if !names.insert(ident(&module.name)?.to_string()) {
                return Err(format!("Duplicate module {}", module.name));
            }
        }
        if !names.contains(self.top.as_str()) {
            return Err(format!("Unknown top {}", self.top));
        }
        let mut firrtl = format!("FIRRTL version {FIRRTL_VERSION}\ncircuit {}:\n", self.top);
        let mut files = IndexSet::new();
        let mut interfaces = std::collections::HashMap::new();
        for module in &mut self.modules {
            module.infer(&mut interfaces, module.name == self.top)?;
            module
                .emit(&self.top, &names, &mut firrtl, &mut files)
                .map_err(|e| format!("{}: {e}", module.name))?;
        }
        Ok(Emission {
            firrtl,
            files: files.into_iter().collect(),
            latches: vec![],
        })
    }
}
