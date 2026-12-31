//! Pre-lowering source facts. SSA and block ids are scoped to one inspection.
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub type Attributes = Map<String, Value>;
pub type Modules = IndexMap<String, Summary>;

pub fn text<'a>(attrs: &'a Attributes, key: &str) -> Result<&'a str, String> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing source attribute {key}"))
}

pub fn number(attrs: &Attributes, key: &str) -> Result<usize, String> {
    attrs
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| format!("Missing integer attribute {key}"))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Origin {
    pub file: String,
    pub name: String,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Type {
    #[serde(rename = "type")]
    pub spelling: String,
    pub kind: String,
    pub width: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<Field>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element: Option<Box<Type>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub four_state: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Field {
    pub name: String,
    pub flip: bool,
    pub type_info: Type,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Port {
    pub name: String,
    pub direction: String,
    #[serde(rename = "type")]
    pub spelling: String,
    pub width: Option<usize>,
    pub type_info: Type,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ssa {
    pub id: u32,
    #[serde(rename = "type")]
    pub spelling: String,
    pub width: Option<usize>,
    pub type_info: Type,
    pub location: String,
    pub origins: Vec<Origin>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Operation {
    pub name: String,
    pub location: String,
    pub origins: Vec<Origin>,
    pub attributes: Attributes,
    pub ports: Vec<Port>,
    pub operands: Vec<u32>,
    pub results: Vec<Ssa>,
    pub successors: Vec<u32>,
    pub regions: Vec<Region>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Region {
    pub blocks: Vec<Block>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Block {
    pub id: u32,
    pub arguments: Vec<Ssa>,
    pub operations: Vec<Operation>,
}

impl Operation {
    pub fn visit(&self, f: &mut impl FnMut(&Self)) {
        f(self);
        for region in &self.regions {
            for block in &region.blocks {
                for op in &block.operations {
                    op.visit(f);
                }
            }
        }
    }

    pub fn body(&self) -> Result<&Block, String> {
        self.regions
            .first()
            .and_then(|r| r.blocks.first())
            .ok_or_else(|| format!("Missing body in {}", self.name))
    }

    pub fn result(&self) -> Result<&Ssa, String> {
        self.results
            .first()
            .ok_or_else(|| format!("Missing result in {}", self.name))
    }

    pub fn attr(&self, key: &str) -> Result<&str, String> {
        text(&self.attributes, key)
    }

    pub fn index(&self, key: &str) -> Result<usize, String> {
        number(&self.attributes, key)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Summary {
    pub ports: Vec<Port>,
    pub origins: Vec<Origin>,
    pub instances: Vec<Instance>,
    pub processes: Vec<Process>,
    pub writes: Vec<Write>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Instance {
    pub name: String,
    pub module: String,
    pub origins: Vec<Origin>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Process {
    pub kind: String,
    pub events: Vec<Event>,
    pub writes: Vec<Write>,
    pub origins: Vec<Origin>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub edge: String,
    pub origins: Vec<Origin>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Write {
    pub kind: String,
    pub origins: Vec<Origin>,
}

/// Build the same summary from a complete operation tree or from the
/// expression-free event stream used for large Moore designs.
#[derive(Default)]
pub struct Summaries {
    modules: Modules,
    module_depth: Option<usize>,
    process_depth: Option<usize>,
}

impl Summaries {
    pub fn finish(self) -> Modules {
        self.modules
    }

    pub fn from_tree(op: &Operation) -> Result<Modules, String> {
        let mut summaries = Self::default();
        summaries.walk(op, 0)?;
        Ok(summaries.finish())
    }

    fn walk(&mut self, op: &Operation, depth: usize) -> Result<(), String> {
        self.visit(&op.name, depth, &op.origins, &op.attributes, &op.ports)?;
        for region in &op.regions {
            for block in &region.blocks {
                for child in &block.operations {
                    self.walk(child, depth + 1)?;
                }
            }
        }
        Ok(())
    }

    pub fn visit(
        &mut self,
        name: &str,
        depth: usize,
        origins: &[Origin],
        attrs: &Attributes,
        ports: &[Port],
    ) -> Result<(), String> {
        if self.module_depth.is_some_and(|d| depth <= d) {
            self.module_depth = None;
        }
        if self.process_depth.is_some_and(|d| depth <= d) {
            self.process_depth = None;
        }
        if matches!(name, "moore.module" | "firrtl.module" | "firrtl.extmodule") {
            let key = text(attrs, "sym_name")?;
            let summary = Summary {
                ports: ports.to_vec(),
                origins: origins.to_vec(),
                ..Default::default()
            };
            if self.modules.insert(key.to_owned(), summary).is_some() {
                return Err(format!("Duplicate source module {key}"));
            }
            self.module_depth = Some(depth);
            self.process_depth = None;
            return Ok(());
        }

        let Some(m) = self
            .modules
            .last_mut()
            .filter(|_| self.module_depth.is_some())
            .map(|(_, m)| m)
        else {
            return Ok(());
        };
        let active = m
            .processes
            .last_mut()
            .filter(|_| self.process_depth.is_some());
        match name {
            "moore.instance" | "firrtl.instance" => m.instances.push(Instance {
                name: text(attrs, "instanceName")
                    .or_else(|_| text(attrs, "name"))?
                    .to_owned(),
                module: text(attrs, "moduleName")?.to_owned(),
                origins: origins.to_vec(),
            }),
            "moore.procedure" => {
                const KINDS: [&str; 6] = [
                    "initial",
                    "final",
                    "always",
                    "always_comb",
                    "always_latch",
                    "always_ff",
                ];
                let kind = KINDS
                    .get(number(attrs, "kind")?)
                    .ok_or("Invalid Moore procedure kind")?;
                self.process_depth = Some(depth);
                m.processes.push(Process {
                    kind: (*kind).into(),
                    events: vec![],
                    writes: vec![],
                    origins: origins.to_vec(),
                });
            }
            "moore.detect_event" => {
                if let Some(p) = active {
                    const EDGES: [&str; 4] = ["any_change", "posedge", "negedge", "both_edges"];
                    let edge = EDGES
                        .get(number(attrs, "edge")?)
                        .ok_or("Invalid Moore event kind")?;
                    p.events.push(Event {
                        edge: (*edge).into(),
                        origins: origins.to_vec(),
                    });
                }
            }
            "moore.assign"
            | "moore.blocking_assign"
            | "moore.nonblocking_assign"
            | "firrtl.connect"
            | "firrtl.matchingconnect" => {
                let writes = if let Some(p) = active {
                    &mut p.writes
                } else {
                    &mut m.writes
                };
                writes.push(Write {
                    kind: name.rsplit('.').next().unwrap_or(name).into(),
                    origins: origins.to_vec(),
                });
            }
            _ => (),
        }
        Ok(())
    }
}
