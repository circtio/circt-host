//! Recover a fixed configuration directly from typed FIRRTL, preserving
//! operation origins, aggregate directions and SSA identities.

use crate::{source::Operation, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

pub fn raise(root: &Operation, top: Option<&str>, path: Option<&str>) -> Result<Value> {
    let circuit = root
        .body()?
        .operations
        .first()
        .filter(|op| op.name == "firrtl.circuit")
        .ok_or("Expected a FIRRTL circuit")?;
    let top = top
        .filter(|t| !t.is_empty())
        .unwrap_or(circuit.attr("name")?);
    let body = &circuit.body()?.operations;
    let mut names = HashSet::new();
    for op in body {
        if op.name != "firrtl.module" {
            return Err(format!("Unsupported circuit declaration {}", op.name));
        }
        let name = op.attr("sym_name")?;
        if !names.insert(name) {
            return Err(format!("Duplicate FIRRTL module {name}"));
        }
    }
    if !names.contains(top) {
        return Err(format!("Missing FIRRTL top {top}"));
    }
    let mut report =
        json!({"top":top,"metadata":{"frontend":"firrtl","top":top,"modules":{}},"modules":{}});
    for op in body {
        let name = op.attr("sym_name")?;
        let (component, metadata) = recover(name, op, &names, path)?;
        report["modules"][name] = component;
        report["metadata"]["modules"][name] = metadata;
    }
    Ok(report)
}

mod expr;
mod memory;

use crate::source::{Origin, Port, Ssa, Type};
use expr::{operand, Expr, Graph, Id, Signal, Val};
use indexmap::{IndexMap, IndexSet};
use memory::Memory;
use regex::Regex;
use std::{collections::HashMap, rc::Rc, sync::OnceLock};

type Drivers = IndexMap<String, Val>;
type Register = (Val, Option<Val>, Option<Val>);
type Group = (String, Option<String>, bool);

struct Component<'a> {
    name: &'a str,
    modules: &'a HashSet<&'a str>,
    filename: &'a str,
    uses: HashMap<u32, usize>,
    metadata: Value,
    ports: Vec<Value>,
    instances: Vec<Value>,
    storage: Vec<Value>,
    graph: Graph,
    values: HashMap<u32, Val>,
    symbols: HashMap<String, Val>,
    wires: IndexMap<String, usize>,
    registers: IndexMap<String, Register>,
    memories: Vec<Memory>,
    memory_fields: HashSet<String>,
    drivers: Drivers,
    definitions: Drivers,
    required: Vec<String>,
    next_names: HashMap<String, usize>,
}

fn recover(
    name: &str,
    op: &Operation,
    names: &HashSet<&str>,
    path: Option<&str>,
) -> Result<(Value, Value)> {
    let filename = path
        .unwrap_or("input.fir")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("input.fir");
    let file = source_file(op.origins.first().map_or("", |o| &o.file), filename);
    let mut uses = HashMap::new();
    op.visit(&mut |item| {
        for &id in &item.operands {
            *uses.entry(id).or_insert(0) += 1
        }
    });
    let mut c = Component {
        name,
        modules: names,
        filename,
        uses,
        metadata: json!({"source":file,"configuration":"fixed","parameters":{},"locations":{},
            "uninitialized":[],"instances":{},"memories":{}}),
        ports: vec![],
        instances: vec![],
        storage: vec![],
        graph: Graph::default(),
        values: HashMap::new(),
        symbols: HashMap::new(),
        wires: IndexMap::new(),
        registers: IndexMap::new(),
        memories: vec![],
        memory_fields: HashSet::new(),
        drivers: Drivers::new(),
        definitions: Drivers::new(),
        required: vec![],
        next_names: HashMap::new(),
    };
    let body = op.body()?;
    if op.ports.len() != body.arguments.len() {
        return Err(format!("FIRRTL port count mismatch in {name}"));
    }
    for (port, arg) in op.ports.iter().zip(&body.arguments) {
        c.port(port, arg)?;
    }
    c.visit(&body.operations)?;
    c.finish_memories()?;
    for key in &c.required {
        if !c.drivers.contains_key(key) {
            return Err(format!("Undriven FIRRTL port {name}.{key}"));
        }
    }
    let sequential = c.sequential()?;
    let mut combinational = IndexMap::<String, Id>::new();
    for (key, value) in &c.definitions {
        combinational.insert(key.clone(), value.expr()?);
    }
    for (key, value) in &c.drivers {
        if !c.registers.contains_key(key) && !c.memory_fields.contains(key) {
            combinational.insert(key.clone(), value.expr()?);
        }
    }
    let plan = json!({"origins":c.origins(op),"ports":c.ports,"wires":c.wires,"instances":c.instances,
        "storage":c.storage,"expressions":c.graph.nodes,"sequential":sequential,"combinational":combinational});
    Ok((plan, c.metadata))
}

// Keep source maps reproducible across machines, including builds whose
// elaborator recorded absolute Windows paths or parent-directory components.
fn source_file(file: &str, fallback: &str) -> String {
    static CONTROL: OnceLock<Regex> = OnceLock::new();
    let file = if file.is_empty() || file == "<stdin>" {
        fallback
    } else {
        file
    };
    let path = file.replace('\\', "/");
    let clean = CONTROL
        .get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").unwrap())
        .replace_all(&path, "?");
    let parts: Vec<_> = clean
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let absolute = clean.starts_with('/') || parts.first().is_some_and(|p| p.contains(':'));
    let mut selected = &parts[..];
    if absolute || parts.contains(&"..") {
        if let Some(pos) = parts.iter().rposition(|p| *p == "..") {
            selected = &parts[pos + 1..];
        }
        let start = selected
            .iter()
            .position(|part| *part == "src")
            .unwrap_or_else(|| selected.len().saturating_sub(1));
        selected = &selected[start..];
    }
    if selected.is_empty() {
        "input.fir".into()
    } else {
        selected.join("/")
    }
}

fn leaves<'a>(value: &'a Val, flipped: bool, out: &mut Vec<(&'a Val, bool)>) {
    if let Some(children) = &value.children {
        for (i, child) in children.iter().enumerate() {
            let flip = value
                .ty
                .fields
                .as_ref()
                .and_then(|fields| fields.get(i))
                .is_some_and(|f| f.flip);
            leaves(child, flipped != flip, out);
        }
    } else {
        out.push((value, flipped))
    }
}

// Reverse a connection only at a flipped bundle boundary. Repeated subfield
// accesses retrieve the same signal, so later connects override earlier ones.
fn assign_leaves(
    target: &Val,
    source: Option<&Val>,
    f: &mut impl FnMut(&Signal, Option<&Val>) -> Result<()>,
) -> Result<()> {
    let Some(parts) = &target.children else {
        return f(target, source);
    };
    for (i, dst) in parts.iter().enumerate() {
        let src = source
            .map(|s| s.parts().and_then(|p| operand(p, i)))
            .transpose()?;
        if let Some(s) = src.filter(|_| {
            target
                .ty
                .fields
                .as_ref()
                .and_then(|fields| fields.get(i))
                .is_some_and(|f| f.flip)
        }) {
            assign_leaves(s, Some(dst), f)?;
        } else {
            assign_leaves(dst, src, f)?;
        }
    }
    Ok(())
}

fn port_name(op: &Operation, i: usize) -> Result<&str> {
    op.attributes
        .get("portNames")
        .and_then(|names| names.get(i))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing FIRRTL port {i}"))
}

impl Component<'_> {
    fn origins(&self, op: &Operation) -> Vec<Origin> {
        op.origins
            .iter()
            .cloned()
            .map(|mut o| {
                o.file = source_file(&o.file, self.filename);
                o
            })
            .collect()
    }

    fn location(&self, op: &Operation) -> String {
        match self.origins(op).first() {
            Some(o) => format!("{}:{}:{}", o.file, o.line, o.column),
            None => self.metadata["source"].to_string(),
        }
    }

    fn remember(&mut self, name: &str, op: &Operation) {
        self.metadata["locations"][name] = json!(self.origins(op));
    }

    fn uninitialized(&mut self, name: &str) {
        self.metadata["uninitialized"]
            .as_array_mut()
            .unwrap()
            .push(json!(name));
    }

    fn signal(&mut self, ty: &Type, name: &str, wire: bool) -> Result<Val> {
        let mut signal = Signal::new(ty, None);
        signal.name = Some(name.into());
        match ty.kind.as_str() {
            "bundle" => {
                let mut children = vec![];
                for field in ty.fields.as_deref().ok_or("Missing FIRRTL bundle fields")? {
                    children.push(self.signal(
                        &field.type_info,
                        &format!("{name}_{}", field.name),
                        wire,
                    )?);
                }
                signal.children = Some(children);
            }
            "vector" => {
                let mut children = vec![];
                let element = ty
                    .element
                    .as_deref()
                    .ok_or("Missing FIRRTL vector element")?;
                for i in 0..ty.count.ok_or("Missing FIRRTL vector length")? {
                    children.push(self.signal(element, &format!("{name}_{i}"), wire)?);
                }
                signal.children = Some(children);
            }
            "uint" | "sint" | "clock" | "async_reset" => {
                let width = ty
                    .width
                    .filter(|w| *w > 0)
                    .ok_or_else(|| format!("Unsupported FIRRTL width for {name}"))?;
                if self.symbols.contains_key(name) {
                    return Err(format!("Duplicate FIRRTL identifier {}.{name}", self.name));
                }
                if wire {
                    self.wires.insert(name.into(), width);
                }
                signal.id = Some(self.graph.add(Expr::Signal(name.into())));
            }
            _ => {
                return Err(format!(
                    "Unsupported FIRRTL type {} for {name}",
                    ty.spelling
                ))
            }
        }
        let signal = Rc::new(signal);
        if signal.children.is_none() {
            self.symbols.insert(name.into(), signal.clone());
        }
        Ok(signal)
    }

    fn symbol(&self, key: &str) -> Result<Val> {
        self.symbols
            .get(key)
            .cloned()
            .ok_or_else(|| format!("Unknown FIRRTL signal {key}"))
    }

    fn driver(&self, key: &str) -> Result<Val> {
        self.drivers
            .get(key)
            .cloned()
            .ok_or_else(|| format!("Undriven FIRRTL signal {key}"))
    }

    fn port(&mut self, port: &Port, arg: &Ssa) -> Result<()> {
        let value = self.signal(&port.type_info, &port.name, false)?;
        let output = port.direction == "out";
        let mut parts = vec![];
        leaves(&value, output, &mut parts);
        let mut members = vec![];
        for (leaf, out) in parts {
            let name = leaf.key()?;
            if out {
                self.required.push(name.into());
            }
            members.push(json!([name, leaf.width()?, out]));
        }
        let mut desc = json!({"name":port.name,"output":output,"width":port.width});
        let ty = &port.type_info;
        if let Some(element) = ty
            .element
            .as_ref()
            .filter(|t| t.fields.is_none() && t.element.is_none())
        {
            desc["count"] = json!(ty.count);
            desc["width"] = json!(element.width);
        } else if value.children.is_some() {
            desc["members"] = json!(members);
        }
        self.ports.push(desc);
        self.values.insert(arg.id, value);
        Ok(())
    }

    fn visit(&mut self, ops: &[Operation]) -> Result<()> {
        for op in ops {
            self.statement(op)
                .map_err(|e| format!("{} {} at {}: {e}", self.name, op.name, self.location(op)))?;
        }
        Ok(())
    }

    fn statement(&mut self, op: &Operation) -> Result<()> {
        let kind = op.name.strip_prefix("firrtl.").unwrap_or(&op.name);
        let args = op
            .operands
            .iter()
            .map(|id| {
                self.values
                    .get(id)
                    .cloned()
                    .ok_or_else(|| format!("Unresolved FIRRTL operand {id}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let a = || operand(&args, 0);
        let value = match kind {
            "when" => return self.conditional(op, a()?),
            "matchingconnect" | "connect" => return self.connect(a()?, operand(&args, 1)?),
            "subfield" => operand(a()?.parts()?, op.index("fieldIndex")?)?.clone(),
            "subindex" => operand(a()?.parts()?, op.index("index")?)?.clone(),
            "instance" => return self.instance(op),
            "mem" => return self.memory(op),
            "node" => self.node(op, a()?)?,
            "wire" | "reg" | "regreset" => self.declaration(op, &args, kind)?,
            _ => self.graph.operation(op, kind, &args)?,
        };
        self.values.insert(op.result()?.id, value);
        Ok(())
    }

    fn node(&mut self, op: &Operation, source: &Val) -> Result<Val> {
        let result = op.result()?;
        let name = op.attr("name")?;
        if name.starts_with('_')
            && self.uses.get(&result.id) == Some(&1)
            && source.children.is_none()
            && self.graph.cost(source.expr()?) < 92
        {
            return Ok(source.clone());
        }
        let target = self.signal(&result.type_info, name, true)?;
        self.remember(name, op);
        assign_leaves(&target, Some(source), &mut |leaf, rhs| {
            let rhs = rhs.ok_or("Missing FIRRTL node definition")?;
            self.definitions
                .insert(leaf.key()?.into(), self.graph.fit(rhs, &leaf.ty)?);
            Ok(())
        })?;
        Ok(target)
    }

    fn declaration(&mut self, op: &Operation, args: &[Val], kind: &str) -> Result<Val> {
        let name = op.attr("name")?;
        let target = self.signal(&op.result()?.type_info, name, true)?;
        self.remember(name, op);
        if kind == "wire" {
            return Ok(target);
        }
        let clock = operand(args, 0)?;
        if clock.name.is_none() {
            return Err("Register needs a named clock".into());
        }
        assign_leaves(&target, args.get(2), &mut |leaf, initial| {
            let key = leaf.key()?;
            let initial = initial
                .map(|rhs| self.graph.fit(rhs, &leaf.ty))
                .transpose()?;
            if initial.is_none() {
                self.uninitialized(key)
            }
            self.registers
                .insert(key.into(), (clock.clone(), args.get(1).cloned(), initial));
            // A path with no assignment holds the previous register value.
            self.drivers.insert(key.into(), self.symbol(key)?);
            Ok(())
        })?;
        Ok(target)
    }

    fn instance(&mut self, op: &Operation) -> Result<()> {
        let name = op.attr("name")?;
        let module = op.attr("moduleName")?;
        if !self.modules.contains(module) {
            return Err(format!("Unknown FIRRTL component {module}"));
        }
        self.remember(name, op);
        self.metadata["instances"][name] = json!(module);
        let mut connections = vec![];
        let prefix = format!("{name}_");
        for (i, result) in op.results.iter().enumerate() {
            let value = self.signal(
                &result.type_info,
                &format!("{prefix}{}", port_name(op, i)?),
                true,
            )?;
            let output = op
                .attributes
                .get("portDirections")
                .and_then(|dirs| dirs.get(i))
                .and_then(Value::as_u64)
                .ok_or("Missing FIRRTL port direction")?
                == 1;
            let mut parts = vec![];
            leaves(&value, output, &mut parts);
            for (leaf, out) in parts {
                let key = leaf.key()?;
                if !out {
                    self.required.push(key.into())
                }
                connections.push(json!([&key[prefix.len()..], key, out]));
            }
            self.values.insert(result.id, value);
        }
        self.instances
            .push(json!({"name":name,"module":module,"connections":connections}));
        Ok(())
    }

    fn connect(&mut self, target: &Val, source: &Val) -> Result<()> {
        assign_leaves(target, Some(source), &mut |leaf, rhs| {
            let rhs = rhs.ok_or("Missing FIRRTL source")?;
            let fitted = if rhs.id.is_some() {
                self.graph.fit(rhs, &leaf.ty)?
            } else {
                rhs.clone()
            };
            self.drivers.insert(leaf.key()?.into(), fitted);
            Ok(())
        })
    }

    fn conditional(&mut self, op: &Operation, predicate: &Val) -> Result<()> {
        // Both arms inherit the same previous drivers. Merging the final
        // drivers restores FIRRTL's last-connect priority after each when.
        let previous = std::mem::take(&mut self.drivers);
        let mut arms = [Drivers::new(), Drivers::new()];
        for (i, arm) in arms.iter_mut().enumerate() {
            self.drivers = previous.clone();
            if let Some(region) = op.regions.get(i) {
                for block in &region.blocks {
                    self.visit(&block.operations)?;
                }
            }
            *arm = std::mem::take(&mut self.drivers);
        }
        self.drivers = previous;
        let [yes, no] = arms;
        let keys: IndexSet<_> = yes.keys().chain(no.keys()).collect();
        for key in keys {
            let (a, b) = (yes.get(key), no.get(key));
            if a.zip(b).is_some_and(|(x, y)| Rc::ptr_eq(x, y)) {
                continue;
            }
            let symbol = self.symbol(key)?;
            let valid = (a.filter(|v| v.id.is_some()), b.filter(|v| v.id.is_some()));
            let merged = match valid {
                (Some(x), Some(y)) => {
                    let value = self.graph.select(predicate, x, y, &symbol.ty)?;
                    if self.graph.cost(value.expr()?) < 90 || self.memory_fields.contains(key) {
                        value
                    } else {
                        let n = self.next_names.entry(key.clone()).or_default();
                        *n += 1;
                        let name = format!("{key}_next_{n}");
                        let wire = self.signal(&value.ty, &name, true)?;
                        self.remember(&name, op);
                        self.definitions.insert(name, value);
                        wire
                    }
                }
                // CHIRRTL uses invalid defaults on disabled memory ports.
                (Some(v), _) | (_, Some(v)) if self.memory_fields.contains(key) => v.clone(),
                _ => Rc::new(Signal::new(&symbol.ty, None)),
            };
            self.drivers.insert(key.clone(), merged);
        }
        Ok(())
    }

    fn sequential(&mut self) -> Result<Vec<Value>> {
        let mut groups = IndexMap::<Group, Vec<Value>>::new();
        for (key, (clock, reset, init)) in &self.registers {
            let initial = init
                .as_ref()
                .and_then(|v| v.number.as_ref())
                .map(|n| n.to_string());
            let mut input = self.driver(key)?;
            let mut reset = reset.as_ref();
            let asynchronous = reset.is_some_and(|v| v.ty.kind == "async_reset");
            if let Some(control) = reset.filter(|r| r.name.is_none() || initial.is_none()) {
                if asynchronous {
                    return Err("Dynamic asynchronous reset value".into());
                }
                let ty = &self.symbol(key)?.ty;
                input = self.graph.select(
                    control,
                    init.as_ref().ok_or("Missing reset initializer")?,
                    &input,
                    ty,
                )?;
                reset = None;
            }
            let group = (
                clock.key()?.into(),
                reset.and_then(|v| v.name.clone()),
                asynchronous,
            );
            groups
                .entry(group)
                .or_default()
                .push(json!([key, initial, input.expr()?]));
        }
        Ok(groups.into_iter().map(|((clock,reset,asynchronous),registers)|json!({
            "clock":clock,"reset":reset,"reset_kind":if asynchronous{"async"}else{"sync"},"registers":registers
        })).collect())
    }
}
