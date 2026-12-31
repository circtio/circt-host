//! Hardware construction is local to one module. Operands are indices into
//! the module's expression arena. A value references earlier expressions,
//! whereas a named signal can refer forward (including register feedback).
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

pub type Width = u32;
/// The pinned MLIR IntegerType::kMaxWidth. A single hardware integer must
/// fit this range even if the containing vector or memory is larger.
pub const MAX_WIDTH: Width = (1 << 24) - 1;
pub(crate) fn valid_width(bits: Width) -> bool {
    (1..=MAX_WIDTH).contains(&bits)
}
pub type Id = usize;
pub type Origin = (String, u32);

/// Definition order is observable in the exported source and diagnostics.
#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Module {
    pub name: String,
    pub parameters: Vec<(String, String)>,
    pub ports: Vec<Port>,
    pub nets: Vec<Net>,
    pub regs: Vec<Register>,
    pub exprs: Vec<Expr>,
    pub assigns: Vec<Assignment>,
    pub processes: Vec<Process>,
    pub instances: Vec<Instance>,
    pub memories: Vec<Memory>,
    pub write_ports: Vec<Write>,
    pub sync_read_ports: Vec<Read>,
}

impl Module {
    pub fn new(name: impl Into<String>) -> Self {
        Module {
            name: name.into(),
            ..Self::default()
        }
    }

    pub fn port(
        &mut self,
        name: impl Into<String>,
        direction: Direction,
        width: Width,
    ) -> &mut Port {
        self.ports.push(Port {
            name: name.into(),
            direction,
            width,
            aggregate: None,
            member: None,
            default: None,
        });
        self.ports.last_mut().unwrap()
    }

    pub fn expr(&mut self, value: Expr) -> Id {
        let id = self.exprs.len();
        self.exprs.push(value);
        id
    }

    pub fn connect(&mut self, target: impl Into<String>, expr: Id) -> &mut Assignment {
        self.assigns.push(Assignment::new(target, expr));
        self.assigns.last_mut().unwrap()
    }

    pub(crate) fn check_id(&self, id: Id) -> Result<(), String> {
        if id < self.exprs.len() {
            Ok(())
        } else {
            Err(format!("Unknown expression {id} in {}", self.name))
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    In,
    Out,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Member {
    Index(usize),
    Field(String),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    pub name: String,
    pub direction: Direction,
    pub width: Width,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<Member>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Net {
    pub name: String,
    pub width: Width,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Register {
    pub name: String,
    pub width: Width,
    pub preset: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub target: String,
    pub expr: Id,
    pub origin: Option<Origin>,
}

impl Assignment {
    pub fn new(target: impl Into<String>, expr: Id) -> Self {
        Self {
            target: target.into(),
            expr,
            origin: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Statement {
    Assign(Assignment),
    When {
        condition: Id,
        #[serde(rename = "then")]
        yes: Vec<Statement>,
        #[serde(default, rename = "else")]
        no: Vec<Statement>,
    },
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResetKind {
    Sync,
    #[default]
    Async,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Process {
    pub clock: Option<String>,
    pub reset: Option<String>,
    pub reset_kind: ResetKind,
    pub reset_active_low: bool,
    pub reset_values: IndexMap<String, String>,
    pub statements: Vec<Statement>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    pub name: String,
    pub module_name: String,
    #[serde(default)]
    pub parameters: Vec<(String, String)>,
    #[serde(default)]
    pub connections: IndexMap<String, Binding>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Binding {
    Signal(String),
    Value(Id),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Memory {
    pub name: String,
    pub width: Width,
    pub depth: usize,
    #[serde(default)]
    pub initial_data: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    pub memory: String,
    pub clock: String,
    pub addr: Id,
    pub data: Id,
    pub enable: Id,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    pub memory: String,
    pub clock: String,
    pub addr: Id,
    pub data: String,
    pub enable: Option<Id>,
}

/// The first element of each expression is the exact result width.
/// Integer literals and case labels use decimal strings of arbitrary precision.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Expr {
    Signal(Width, String),
    Literal(Width, String),
    Unary(Width, String, Id),
    /// Explicit result width, operands already sized.
    Binary(Width, String, Id, Id),
    /// Checked generator width, implicit operand extension or truncation.
    Infix(Width, String, Id, Id),
    Mux(Width, Id, Id, Id),
    Slice(Width, Id, Width),
    Resize(Width, Id),
    Concat(Width, Vec<Id>),
    /// Synth gate projection only. A one inverts the corresponding input.
    AndInverter(Width, Vec<Id>, Vec<u32>),
    Case(Width, Id, Vec<(Vec<String>, Id)>, Option<Id>),
    MemoryRead(Width, String, Id),
}

impl Expr {
    pub fn width(&self) -> Width {
        use Expr::*;
        match self {
            Signal(w, ..)
            | Literal(w, ..)
            | Unary(w, ..)
            | Binary(w, ..)
            | Infix(w, ..)
            | Mux(w, ..)
            | Slice(w, ..)
            | Resize(w, ..)
            | Concat(w, ..)
            | AndInverter(w, ..)
            | Case(w, ..)
            | MemoryRead(w, ..) => *w,
        }
    }

    /// Operands in reverse evaluation order. A grouped case generates one
    /// selector and one arm use per label, even for equal branch values.
    pub(crate) fn push_inputs(&self, stack: &mut Vec<Id>) {
        use Expr::*;
        match self {
            Signal(..) | Literal(..) => (),
            Unary(_, _, x) | Resize(_, x) | Slice(_, x, _) | MemoryRead(_, _, x) => stack.push(*x),
            Binary(_, _, a, b) | Infix(_, _, a, b) => stack.extend([*b, *a]),
            Mux(_, c, a, b) => stack.extend([*b, *a, *c]),
            Concat(_, inputs) | AndInverter(_, inputs, _) => stack.extend(inputs.iter().rev()),
            Case(_, selector, arms, default) => {
                stack.extend(*default);
                for (keys, branch) in arms {
                    for _ in keys {
                        stack.extend([*branch, *selector]);
                    }
                }
            }
        }
    }
}
