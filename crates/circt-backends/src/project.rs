//! Project verified SSA identities to the shared typed builder arena. Visiting
//! an instance preserves its positional pin order. Registers and outputs are
//! bound before their drivers, so sequential feedback needs no substitution.
mod expressions;
mod memory;
mod synth;
use super::{design::*, names::*};
use circt_projection::{
    Assignment, Binding, Direction, Expr, Id, Instance, Module, Net, Process, Register, ResetKind,
    Statement,
};
use indexmap::IndexMap;
use memory::Array;
use serde_json::{Map, Value};
use std::collections::HashMap;

impl Design {
    fn normalized(&self) -> Res<Option<Self>> {
        if !self.order.iter().any(|name| {
            self.definitions[name]
                .operations
                .iter()
                .any(|op| op.name == "llhd.sig")
        }) {
            return Ok(None);
        }
        let hw = self.tools().host("project", &self.order, self.bytecode())?;
        let code = self.tools().verify(&hw)?;
        let resolved = self
            .tools()
            .host("resolve-signals", &[] as &[&str], &code)?;
        Self::from_mlir(self.tools(), &resolved, Some(self.top())).map(Some)
    }

    /// Requested only by graphical debuggers. Keep names in the same
    /// instance order as the HW operations presented to the caller.
    pub fn physical_names(&self) -> Res<Value> {
        let normalized = self.normalized()?;
        let d = normalized.as_ref().unwrap_or(self);
        let (frames, _) = scopes(&d.definitions, d.top(), "", false)?;
        Ok(Value::Array(
            frames
                .into_iter()
                .map(|s| {
                    serde_json::json!({
                        "labels":s.labels,"children":s.children.values().collect::<Vec<_>>()
                    })
                })
                .collect(),
        ))
    }
    pub fn library_modules(tools: &crate::Toolchain, source: &[u8]) -> Res<Vec<Module>> {
        let code = tools.verify(source)?;
        let defs = read_definitions(&tools.host("inspect", &[] as &[&str], &code)?)?;
        let hints = HashMap::new();
        defs.values()
            .filter(|d| !d.is_external())
            .map(|d| project(&defs, d.name(), "", true, false, &hints))
            .collect()
    }
    pub fn local_modules(&self) -> Res<Vec<Module>> {
        self.modules_with_names(&HashMap::new())
    }
    pub fn modules_with_names(&self, hints: &HashMap<String, String>) -> Res<Vec<Module>> {
        let normalized = self.normalized()?;
        let design = normalized.as_ref().unwrap_or(self);
        let empty = HashMap::new();
        let verified = if normalized.is_some() { &empty } else { hints };
        design
            .order
            .iter()
            .map(|name| project(&design.definitions, name, "", true, false, verified))
            .collect()
    }
    pub fn flat(&self, prefix: &str) -> Res<Module> {
        self.executable()?;
        let normalized = self.normalized()?;
        let design = normalized.as_ref().unwrap_or(self);
        let mut prefix = prefix.to_string();
        if !prefix.is_empty() && !prefix.ends_with("__") {
            prefix.push_str("__")
        }
        project(
            &design.definitions,
            design.top(),
            &prefix,
            false,
            false,
            &HashMap::new(),
        )
    }
}

fn parameters(attrs: &Map<String, Value>) -> Vec<(String, String)> {
    attrs
        .get("parameters")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.to_owned(), value.to_string()))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Key {
    Value(u32),
    Slice(u32, u32, u32),
}

#[derive(Copy, Clone, Debug)]
enum Data {
    Bit(Id),
    Array(usize),
}
impl Data {
    fn bit(self) -> Res<Id> {
        if let Self::Bit(id) = self {
            Ok(id)
        } else {
            Err("Expected an integer value".into())
        }
    }
    fn array(self) -> Res<usize> {
        if let Self::Array(id) = self {
            Ok(id)
        } else {
            Err("Expected an array operand".into())
        }
    }
}

struct Local<'a> {
    scope: &'a Scope,
    def: &'a Definition,
    producers: HashMap<u32, usize>,
    widths: HashMap<u32, u32>,
    values: HashMap<Key, Data>,
    outputs: Vec<Id>,
    arrays: Vec<Array>,
    read_latencies: HashMap<u32, u32>,
}
impl<'a> Local<'a> {
    fn new(scope: &'a Scope, def: &'a Definition) -> Self {
        let mut producers = HashMap::new();
        let mut widths = HashMap::new();
        for (i, p) in def.inputs().enumerate() {
            widths.insert(i as u32, p.width);
        }
        for (i, op) in def.operations.iter().enumerate() {
            for r in &op.results {
                producers.insert(r.id, i);
                widths.insert(r.id, r.width);
            }
        }
        Self {
            scope,
            def,
            producers,
            widths,
            values: HashMap::new(),
            outputs: Vec::new(),
            arrays: Vec::new(),
            read_latencies: HashMap::new(),
        }
    }
    fn bind(&mut self, id: u32, data: Data) {
        self.values.insert(Key::Value(id), data);
    }
    fn get(&self, id: u32) -> Res<Data> {
        self.values
            .get(&Key::Value(id))
            .copied()
            .ok_or_else(|| format!("Unresolved result {id} in {}", self.def.name()))
    }
}

struct Frame<'a> {
    defs: &'a Definitions,
    scopes: &'a [Scope],
    hints: &'a HashMap<String, String>,
    local: bool,
    synth: bool,
    taken: Taken,
    model: Module,
    here: Local<'a>,
    one: Option<Id>,
}
fn project(
    defs: &Definitions,
    top: &str,
    prefix: &str,
    local: bool,
    synth: bool,
    hints: &HashMap<String, String>,
) -> Res<Module> {
    let (scopes, taken) = scopes(defs, top, prefix, local)?;
    let mut model = Module::new(top);
    model.parameters = parameters(&defs[top].attributes);
    let here = Local::new(&scopes[0], &defs[top]);
    let mut f = Frame {
        defs,
        scopes: &scopes,
        hints,
        local,
        synth,
        taken,
        here,
        model,
        one: None,
    };
    // Iterate both the instance tree and expression graph explicitly. The
    // host's stack limit (including FFI callers) must not limit circuit depth.
    let mut stack = Vec::new();
    let mut pc = 0;
    f.declare()?;
    loop {
        if let Some(op) = f.here.def.operations.get(pc) {
            if op.name == "hw.instance" && !local {
                let child = &scopes[f.here.scope.children[&pc]];
                let next = Local::new(child, &defs[&child.module]);
                stack.push((std::mem::replace(&mut f.here, next), pc));
                f.declare()?;
                pc = 0;
                continue;
            }
            f.visit(op)?;
        } else {
            if synth {
                for (i, op) in f
                    .here
                    .def
                    .operations
                    .iter()
                    .enumerate()
                    .filter(|(_, op)| synth::state_mux(op) && op.results[0].depth == 0)
                {
                    let signal = f.here.get(op.results[0].id)?.bit()?;
                    let args = op
                        .operands
                        .iter()
                        .map(|&id| f.value(id))
                        .collect::<Res<Vec<_>>>()?;
                    let data = f.expression(i, op, &args)?.bit()?;
                    f.model.connect(f.name(signal)?, data);
                }
            } else if !local {
                f.expose();
            }
            let Some((parent, instance)) = stack.pop() else {
                break;
            };
            let child = std::mem::replace(&mut f.here, parent);
            pc = instance;
            let op = &f.here.def.operations[instance];
            for (p, &id) in child.def.inputs().zip(&op.operands) {
                let data = f.bit(id)?;
                f.model.connect(&child.scope.labels[&p.name], data);
            }
        }
        pc += 1;
    }
    Ok(f.model)
}

impl<'a> Frame<'a> {
    fn fresh(&mut self, label: &str) -> String {
        self.taken.fresh(&self.here.scope.prefix, label)
    }
    fn storage(&mut self, i: usize, default: String) -> String {
        let scope = self.here.scope;
        if let Some(label) = scope.storage.get(&i) {
            scope.labels[label].clone()
        } else {
            self.fresh(&default)
        }
    }
    fn signal(&mut self, width: u32, name: impl Into<String>) -> Id {
        self.model.expr(Expr::Signal(width, name.into()))
    }
    fn width(&self, id: Id) -> u32 {
        self.model.exprs[id].width()
    }
    fn name(&self, id: Id) -> Res<String> {
        match &self.model.exprs[id] {
            Expr::Signal(_, name) => Ok(name.clone()),
            _ => Err("Expected a named signal".into()),
        }
    }
    fn net(&mut self, name: String, width: u32) -> Id {
        self.model.nets.push(Net {
            name: name.clone(),
            width,
        });
        self.signal(width, name)
    }
    fn wire(&mut self, name: String, data: Id) -> Id {
        let n = self.net(name.clone(), self.width(data));
        self.model.connect(name, data);
        n
    }
    fn materialize(&mut self, id: Id, base: &str) -> String {
        if let Expr::Signal(_, name) = &self.model.exprs[id] {
            return name.clone();
        }
        let name = self.fresh(base);
        self.wire(name.clone(), id);
        name
    }
    fn literal(&mut self, n: impl ToString, width: u32) -> Id {
        self.model.expr(Expr::Literal(width, n.to_string()))
    }
    fn mux(&mut self, c: Id, t: Id, f: Id) -> Id {
        self.model.expr(Expr::Mux(self.width(t), c, t, f))
    }
    fn unsupported(&self, op: &Operation, reason: &str) -> String {
        format!("{} {}", self.here.def.name(), op.error(reason))
    }

    fn declare(&mut self) -> Res<()> {
        let scope = self.here.scope;
        let def = self.here.def;
        let mut input = 0;
        for p in &def.ports {
            let name = &scope.labels[&p.name];
            if p.width == 0 {
                return Err(format!("Unsupported port type {} on {name}", p.ty));
            }
            let signal = self.signal(p.width, name);
            let direction = if p.direction == "in" {
                Direction::In
            } else {
                Direction::Out
            };
            if let Some(id) = scope.state_outputs.get(&p.name) {
                self.here.bind(*id, Data::Bit(signal));
            } else if scope.prefix.is_empty() {
                self.model.port(name, direction, p.width);
            } else {
                self.model.nets.push(Net {
                    name: name.clone(),
                    width: p.width,
                });
            }
            if direction == Direction::In {
                self.here.bind(input, Data::Bit(signal));
                input += 1;
            } else {
                self.here.outputs.push(signal);
            }
        }
        for (i, op) in def
            .operations
            .iter()
            .enumerate()
            .filter(|(_, op)| op.name == "seq.firmem")
        {
            self.declare_firmem(i, op)?;
        }
        for (i, op) in def.operations.iter().enumerate() {
            match op.name.as_str() {
                _ if self.synth && synth::state_mux(op) && op.output()?.depth == 0 => {
                    let r = op.output()?;
                    let name = self.fresh(&format!("latch_{}", r.id));
                    let net = self.net(name, r.width);
                    self.here.bind(r.id, Data::Bit(net));
                }
                "seq.firmem.read_port"
                    if self.here.read_latencies.get(&op.operands[0]) == Some(&1) =>
                {
                    let out = op.output()?;
                    let name = self.fresh(&format!("read_{}", out.id));
                    let signal = self.signal(out.width, name);
                    self.here.bind(out.id, Data::Bit(signal));
                }
                _ if op.is_register() => {
                    let out = op.output()?;
                    if out.depth > 0 {
                        self.declare_array(i, op)?;
                    } else if !self.here.values.contains_key(&Key::Value(out.id)) {
                        let name = self.storage(i, format!("reg_{}", out.id));
                        let signal = self.signal(out.width, name);
                        self.here.bind(out.id, Data::Bit(signal));
                    }
                }
                "hw.instance" => {
                    let child = &self.defs[op.attribute("moduleName")?];
                    let instance = op.attribute("instanceName")?;
                    for (port, res) in child.outputs().zip(&op.results) {
                        let signal = if self.local {
                            let name = self.fresh(&format!("{instance}.{}", port.name));
                            self.net(name, port.width)
                        } else {
                            self.signal(
                                port.width,
                                &self.scopes[scope.children[&i]].labels[&port.name],
                            )
                        };
                        self.here.bind(res.id, Data::Bit(signal));
                    }
                }
                _ => (),
            }
        }
        if let Some(op) = def.operations.iter().find(|op| op.name == "hw.output") {
            for &id in &op.operands {
                self.value(id)?;
            }
        }
        Ok(())
    }

    fn visit(&mut self, op: &'a Operation) -> Res<()> {
        match op.name.as_str() {
            _ if op.is_register() && op.output()?.depth > 0 => self.array_register(op)?,
            _ if op.is_register() => self.register(op)?,
            "seq.firmem" | "dbg.variable" | "dbg.scope" => (),
            "seq.firmem.write_port" => self.firmem_write(op)?,
            "seq.firmem.read_port" => {
                if self.here.read_latencies.get(&op.operands[0]) == Some(&1) {
                    let args = op
                        .operands
                        .iter()
                        .map(|&id| self.value(id))
                        .collect::<Res<Vec<_>>>()?;
                    self.firmem_read(op, &args)?;
                } else {
                    self.value(op.output()?.id)?;
                }
            }
            "hw.instance" => {
                let child = &self.defs[op.attribute("moduleName")?];
                let mut connections = IndexMap::new();
                for (port, &id) in child.inputs().zip(&op.operands) {
                    connections.insert(port.name.clone(), Binding::Value(self.bit(id)?));
                }
                for (port, r) in child.outputs().zip(&op.results) {
                    let name = self.name(self.here.get(r.id)?.bit()?)?;
                    connections.insert(port.name.clone(), Binding::Signal(name));
                }
                self.model.instances.push(Instance {
                    name: op.attribute("instanceName")?.into(),
                    module_name: child.name().into(),
                    connections,
                    parameters: parameters(&op.attributes),
                });
            }
            "hw.output" => {
                for (&signal, &id) in self.here.outputs.clone().iter().zip(&op.operands) {
                    let source = self.bit(id)?;
                    if source != signal {
                        self.model.connect(self.name(signal)?, source);
                    }
                }
            }
            _ => {
                if op.results.is_empty() {
                    return Err(self.unsupported(op, "unsupported operation"));
                }
                for result in &op.results {
                    self.value(result.id)?;
                }
            }
        }
        Ok(())
    }

    fn expose(&mut self) {
        let scope = self.here.scope;
        for (&i, label) in &scope.probes {
            let op = &self.here.def.operations[i];
            if let Ok(Data::Bit(id)) = self.here.get(op.results[0].id) {
                self.wire(scope.labels[label].clone(), id);
            }
        }
    }
    fn inverted(&self, guard: Id) -> Option<Id> {
        if let Expr::Binary(1, op, a, b) = &self.model.exprs[guard] {
            if op == "^" {
                for (x, y) in [(*a, *b), (*b, *a)] {
                    if matches!(self.model.exprs[x], Expr::Signal(..))
                        && matches!(&self.model.exprs[y],Expr::Literal(_,val) if val=="1")
                    {
                        return Some(x);
                    }
                }
            }
        }
        None
    }
    fn register(&mut self, op: &'a Operation) -> Res<()> {
        let out = op.output()?;
        let target = self.here.get(out.id)?.bit()?;
        let name = self.name(target)?;
        let mut ids = op.operands.iter().copied();
        let mut data = self.bit(ids.next().ok_or("Missing register input")?)?;
        let clock = self.bit(ids.next().ok_or("Missing clock")?)?;
        let clock = self.materialize(clock, &format!("{name}_clock"));
        if op.name == "seq.compreg.ce" {
            let enable = self.bit(ids.next().ok_or("Missing register enable")?)?;
            data = self.mux(enable, data, target);
        }
        let reset_kind = if op.attributes.contains_key("isAsync") {
            ResetKind::Async
        } else {
            ResetKind::Sync
        };
        let mut process = Process {
            clock: Some(clock),
            reset_kind,
            ..Process::default()
        };
        if ids.len() == 2 {
            let guard = self.bit(ids.next().unwrap())?;
            let literal = self.bit(ids.next().unwrap())?;
            if let Expr::Literal(_, n) = &self.model.exprs[literal] {
                process.reset_values.insert(name.clone(), n.clone());
                let inverse = self.inverted(guard);
                process.reset_active_low = inverse.is_some();
                process.reset =
                    Some(self.materialize(inverse.unwrap_or(guard), &format!("{name}_reset")));
            } else if reset_kind == ResetKind::Async {
                return Err(self.unsupported(op, "asynchronous reset requires a constant value"));
            }
            data = self.mux(guard, literal, data);
        } else if ids.len() != 0 {
            return Err(self.unsupported(op, "initial state operand"));
        }
        let preset = op
            .attribute("preset")
            .ok()
            .map(|s| integer(s, out.width).map(|n| n.to_string()))
            .transpose()?;
        self.state(process, name, out.width, preset, data);
        Ok(())
    }
    fn state(
        &mut self,
        mut process: Process,
        name: String,
        width: u32,
        preset: Option<String>,
        data: Id,
    ) {
        self.model.regs.push(Register {
            name: name.clone(),
            width,
            preset,
        });
        process
            .statements
            .push(Statement::Assign(Assignment::new(name, data)));
        self.model.processes.push(process);
    }
}
