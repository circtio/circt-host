//! Recover generators and fixed configurations directly from pre-lowering
//! Moore hierarchy and Slang syntax. No lowered HW graph is involved.
mod assignment;
mod config;
mod connect;
mod control;
mod expression;
mod facts;
mod graph;

use crate::{
    source::{Modules, Summary},
    Result,
};
pub use config::identifier;
use config::{normalize, Config};
pub use facts::Design;
use facts::{index, relative, Body, Fact, Node};
use graph::{bit_length, mask, Graph, Id, Width, BIT};
use indexmap::{IndexMap, IndexSet};
use num_bigint::BigInt;
use num_traits::{One, ToPrimitive, Zero};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
};

// Discovery inserts a configuration after its dependencies, even when
// several parents share the same child specialization.
type Configs = IndexMap<String, Config>;
type Assigns = IndexMap<String, Id>;
type Masks = IndexMap<String, BigInt>;
type Port = (String, String, Width, bool);
type Instance = (
    String,
    String,
    Map<String, Value>,
    Vec<(String, String, String)>,
);
type Fragment = (usize, usize, Id, Node);

fn number(n: &str) -> Result<Value> {
    let n: BigInt = n
        .parse()
        .map_err(|_| "Expected an integral two-state parameter")?;
    Ok(integer(&n))
}

fn integer(n: &BigInt) -> Value {
    serde_json::from_str(&n.to_string()).expect("BigInt is a valid JSON integer")
}

#[derive(Default, Deserialize)]
pub struct Input {
    pub top: String,
    pub root: PathBuf,
    #[serde(default)]
    pub parameters: Map<String, Value>,
    #[serde(default)]
    pub bindings: Map<String, Value>,
}

#[derive(Clone, Default)]
struct Updates {
    reads: Assigns,
    pending: Assigns,
    assigned: Masks,
}

#[derive(Default)]
struct Process {
    updates: Updates,
    guard: Id,
    clock: Option<String>,
    initializing: bool,
    locals: BTreeSet<String>,
    induction: HashSet<String>,
    partial: HashSet<String>,
    // Updates.assigned is intersected at branches. Written is the union
    // across all reachable paths, including conditional and dynamic writes.
    written: Masks,
    split: HashSet<String>,
    projections: HashMap<(Id, usize, usize), Id>,
    forwarding: HashMap<String, Vec<[String; 3]>>,
}

#[derive(Serialize)]
struct Sequential {
    clock: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset_active_low: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset_values: Option<Map<String, Value>>,
    assignments: Assigns,
    initial_values: Map<String, Value>,
}

struct Module<'a> {
    input: &'a Input,
    name: &'a str,
    body: &'a Body,
    config: &'a Config,
    moore: &'a Summary,
    checked: HashSet<Node>,
    graph: Graph,
    controls: Process,
    call_stack: HashSet<Node>,
    names: HashMap<Node, String>,
    reserved: HashSet<String>,
    widths: IndexMap<String, Width>,
    constants: Map<String, Value>,
    ports: Vec<Port>,
    wires: IndexMap<String, Width>,
    arrays: HashMap<String, Vec<String>>,
    memories: IndexMap<String, (usize, usize)>,
    memory_initial: IndexMap<String, Vec<Value>>,
    writes: Vec<[String; 5]>,
    initial: Map<String, Value>,
    inverted: HashMap<String, String>,
    comb: Assigns,
    sequential: Vec<Sequential>,
    instances: Vec<Instance>,
    drivers: HashSet<String>,
    fragments: IndexMap<String, Vec<Fragment>>,
    positions: Map<String, Value>,
    unused: IndexMap<String, Vec<[usize; 2]>>,
    bindings: Map<String, Value>,
    latches: BTreeSet<String>,
}

impl<'a> Module<'a> {
    fn new(
        input: &'a Input,
        name: &'a str,
        body: &'a Body,
        config: &'a Config,
        moore: &'a Summary,
    ) -> Self {
        let mut graph = Graph::default();
        let controls = Process {
            guard: graph.literal(1, 1),
            ..Default::default()
        };
        Self {
            input,
            name,
            body,
            config,
            moore,
            checked: config.checked.clone(),
            graph,
            controls,
            call_stack: HashSet::new(),
            names: HashMap::new(),
            reserved: HashSet::new(),
            widths: IndexMap::new(),
            constants: Map::new(),
            ports: vec![],
            wires: IndexMap::new(),
            arrays: HashMap::new(),
            memories: IndexMap::new(),
            memory_initial: IndexMap::new(),
            writes: vec![],
            initial: Map::new(),
            inverted: HashMap::new(),
            comb: Assigns::new(),
            sequential: vec![],
            instances: vec![],
            drivers: HashSet::new(),
            fragments: IndexMap::new(),
            positions: Map::new(),
            unused: IndexMap::new(),
            bindings: Map::new(),
            latches: BTreeSet::new(),
        }
    }

    fn signal_name(&mut self, id: Node) -> Result<String> {
        if let Some(name) = self.names.get(&id) {
            return Ok(name.clone());
        }
        let sym = &self.body[id];
        let full = sym.text("path");
        let path = full
            .strip_prefix(&format!("{}.", self.body.path))
            .ok_or_else(|| sym.error(format!("Unsupported cross-module reference {full}")))?;
        let name = identifier(&normalize(path).replace('.', "_"))?;
        if !self.reserved.insert(name.clone()) {
            return Err(sym.error(format!(
                "Two source declarations share the target name {name}"
            )));
        }
        self.names.insert(id, name.clone());
        Ok(name)
    }

    fn width(&self, name: &str) -> Result<Width> {
        self.widths
            .get(name)
            .cloned()
            .ok_or_else(|| format!("Unknown source signal {name}"))
    }
    fn reference(&mut self, name: &str) -> Result<Id> {
        Ok(self
            .graph
            .add("signal", self.width(name)?, vec![json!(name)]))
    }
    fn wire(&mut self, name: &str, width: impl Into<Width>) {
        let width = width.into();
        self.widths.insert(name.into(), width.clone());
        self.wires.insert(name.into(), width);
    }
    fn bridge(&mut self, base: String, width: impl Into<Width>) -> String {
        let mut name = base.clone();
        let mut serial = 1;
        while !self.reserved.insert(name.clone()) {
            serial += 1;
            name = format!("{base}_{serial}");
        }
        self.wire(&name, width);
        name
    }

    fn port(&mut self, symbol: Node, direction: &str) -> Result<()> {
        let sym = &self.body[symbol];
        let id = sym.id("internal");
        if id == 0 || !matches!(direction, "in" | "out") {
            return Err(sym.error("Only named input and output ports are supported"));
        }
        let name = self.signal_name(id)?;
        if name != sym.name() {
            return Err(sym.error("Port aliases require an explicit connection"));
        }
        let width = self.config.bits(self.body, id);
        self.widths.insert(name.clone(), width.clone());
        self.ports.push((direction.into(), name, width, sym.signed));
        Ok(())
    }

    fn declare(&mut self, id: Node, indexed: &HashSet<Node>) -> Result<()> {
        let sym = &self.body[id];
        let name = self.signal_name(id)?;
        if sym.flag("unpacked") {
            let (a, b) = sym.bounds();
            if a.min(b) != 0 || !sym.flag("integral") {
                return Err(sym.error("Expected a zero-based array of integral words"));
            }
            let depth = a.abs_diff(b) as usize + 1;
            let width = sym.id("element_width");
            if depth <= 8 && !indexed.contains(&id) {
                let elements = (0..depth)
                    .map(|i| self.bridge(format!("{name}_{i}"), width))
                    .collect();
                self.arrays.insert(name, elements);
            } else {
                self.memories.insert(name, (depth, width));
            }
        } else if !self.widths.contains_key(&name) {
            if let Some(ty) = sym.fields["type_name"].as_str() {
                return Err(sym.error(format!("Non-integral type {ty}")));
            }
            self.wire(&name, self.config.bits(self.body, id));
        }
        Ok(())
    }

    fn driver(&mut self, name: &str, node: Node) -> Result<()> {
        if !self.drivers.insert(name.into()) {
            return Err(self.body[node].error(format!("Multiple drivers for {name}")));
        }
        Ok(())
    }

    fn translate(mut self, configs: &Configs) -> Result<Self> {
        let body = self.body;
        for port in &self.moore.ports {
            let id = *body
                .ports
                .iter()
                .find(|&&x| body[x].name() == port.name)
                .ok_or("Missing matched port")?;
            self.port(id, &port.direction)?;
        }
        let mut processes: Vec<_> = self.moore.processes.iter().collect();
        let indexed = self.indexed_writes();
        for &id in &body.symbols {
            let sym = &body[id];
            if sym.id("delay") != 0 {
                return Err(body[sym.id("delay")]
                    .error("Propagation delays are unsupported in cycle simulation"));
            }
            if sym.kind == "PrimitiveInstance" {
                return Err(sym.error("Primitive instance requires an explicit RTL model"));
            }
            if sym.is_data() {
                self.declare(id, &indexed)?;
            }
        }
        for &id in &body.symbols {
            let sym = &body[id];
            let init = sym.id("initializer");
            match sym.kind() {
                "ContinuousAssign" => {
                    let assignment = &body[sym.id("assignment")];
                    let target = assignment.id("left");
                    let value = self.rhs(target, assignment.id("right"))?;
                    self.continuous(target, value)?;
                }
                "Net" if init != 0 => {
                    let name = self.signal_name(id)?;
                    self.driver(&name, id)?;
                    let value = self.assignment_value(init, self.width(&name)?)?;
                    self.comb.insert(name.clone(), value);
                    self.positions.insert(name, sym.position.value());
                }
                "Variable" | "Port" if init != 0 => {
                    if sym.kind == "Port" && sym.text("direction") != "Out" {
                        continue;
                    }
                    let var = if sym.kind == "Port" {
                        sym.id("internal")
                    } else {
                        id
                    };
                    if body[var].kind != "Variable" {
                        return Err(sym.error("Only variable outputs can have an initial value"));
                    }
                    let name = self.signal_name(var)?;
                    let bits = self.width(&name)?;
                    let literal =
                        self.expr(init, matches!(bits, Width::Param(_)).then_some(bits))?;
                    let value = self
                        .reset_value(literal)
                        .ok_or_else(|| sym.error("Initial value must be constant"))?;
                    self.initial.insert(name, value);
                }
                "ProceduralBlock" => self.process(id, &mut processes)?,
                _ => (),
            }
        }
        if !processes.is_empty() {
            return Err(body.position.error("Unmatched Moore process"));
        }
        for child in &self.config.children {
            self.bind(child, &configs[&child.module])?;
        }
        for seq in &mut self.sequential {
            for name in seq.assignments.keys() {
                if let Some(n) = self.initial.get(name) {
                    seq.initial_values.insert(name.clone(), n.clone());
                }
            }
        }
        self.connect_fragments()?;
        Ok(self)
    }

    fn report(self, notice: &str) -> Result<(Value, Value)> {
        let position = self.body.position.value();
        let mut startup = self.latches.clone();
        for seq in &self.sequential {
            startup.extend(
                seq.assignments
                    .keys()
                    .filter(|k| !self.initial.contains_key(*k))
                    .cloned(),
            );
        }
        let cfg = self.config;
        let classification = if cfg.reusable() { "reusable" } else { "fixed" };
        let mut meta = position.clone();
        meta["definition"] = json!(self.body.definition);
        meta["configuration"] = json!(classification);
        if let Some(reason) = &cfg.reason {
            meta["fixed_reason"] = reason.clone()
        }
        if cfg.reusable() {
            meta["declared_defaults"] = json!(cfg.defaults)
        }
        meta["parameters"] = json!(cfg.values);
        meta["startup_unknown"] = json!(startup);
        meta["locations"] = Value::Object(self.positions);
        meta["instances"] = Value::Object(
            self.instances
                .iter()
                .map(|(n, m, _, _)| (n.clone(), json!(m)))
                .collect(),
        );
        if !self.latches.is_empty() {
            meta["level_sensitive"] = json!(self.latches)
        }
        if !self.bindings.is_empty() {
            meta["bindings"] = Value::Object(self.bindings)
        }
        if !self.unused.is_empty() {
            meta["unused_bits"] = json!(self.unused)
        }
        meta["signed_ports"] = json!(self
            .ports
            .iter()
            .filter_map(|(_, n, _, signed)| signed.then_some(n))
            .collect::<Vec<_>>());
        let mut plan = json!({
            "name":self.name,"position":position,"configuration":classification,"constants":self.constants,
            "parameters":if cfg.reusable(){json!(cfg.values)}else{json!({})},
            "ports":self.ports,"wires":self.wires,"instances":self.instances,"memories":self.memories,
            "writes":self.writes,"memory_initial":self.memory_initial,"sequential":self.sequential,
            "behavior":self.comb,"notice":notice,"definition":self.body.definition
        });
        plan["nodes"] = Value::Array(self.graph.nodes.iter().map(|n| n.as_json()).collect());
        Ok((plan, meta))
    }
}

fn notice(header: &str) -> String {
    let mut lines = vec![];
    for line in header.lines() {
        if line.trim_start().starts_with('\x60') && line.trim_start()[1..].starts_with("timescale")
        {
            continue;
        }
        lines.push(line.trim_end());
        if line.contains("Copyright Header End") {
            break;
        }
    }
    let text = lines.join("\n");
    let lower = text.to_lowercase();
    if ["copyright", "(c)", "license", "spdx-"]
        .iter()
        .any(|key| lower.contains(key))
    {
        text.trim().into()
    } else {
        String::new()
    }
}

// One implementation per reusable family, chosen from the shortest Moore
// specialization name. Parameter values vary; the recovered declarations,
// expressions, instance bindings and behavior must agree structurally.
fn share_generators(modules: &mut Value) {
    let Some(modules) = modules.as_object_mut() else {
        return;
    };
    let mut families = HashMap::<Vec<u8>, Vec<String>>::new();
    for (name, plan) in modules.iter() {
        if plan["configuration"] != "reusable" {
            continue;
        }
        let mut key = plan.clone();
        key["name"] = key["definition"].clone();
        if let Some(params) = key["parameters"].as_object_mut() {
            for n in params.values_mut() {
                *n = json!(1)
            }
        }
        let bytes = serde_json::to_vec(&key).expect("source plan is serializable");
        families.entry(bytes).or_default().push(name.clone());
    }
    for family in families.values().filter(|f| f.len() > 1) {
        let template = family
            .iter()
            .min_by_key(|name| (name.len(), *name))
            .unwrap();
        for name in family {
            modules[name]["template"] = json!(template)
        }
    }
}

pub fn raise(input: &Input, mut design: Design, moore: &Modules) -> Result<Value> {
    design.prepare(&input.root)?;
    let (configs, order) = config::build(input, &design, moore)?;
    let mut report = json!({"top":input.top,"modules":{},"metadata":{"top":input.top,"frontend":"verilog","dialect":"moore",
                        "slang":"10.0.0","semantics":"two-state","modules":{}}});
    let mut registered = HashMap::new();
    let mut translated = HashMap::new();
    for (name, cfg) in &configs {
        let body = &design.bodies[cfg.body];
        let header = design
            .headers
            .get(&body.position.0)
            .map(|s| notice(s))
            .unwrap_or_default();
        let mut module = Module::new(input, name, body, cfg, &moore[name]).translate(&configs)?;
        module.route_concats(&registered)?;
        let storage = module
            .sequential
            .iter()
            .flat_map(|seq| seq.assignments.keys().cloned())
            .collect();
        registered.insert(name.clone(), storage);
        translated.insert(name.as_str(), module.report(&header)?);
    }
    // Preserve the public emission order independently of dependency order.
    for name in order.iter().rev() {
        let (plan, meta) = translated
            .remove(name.as_str())
            .ok_or("Missing translated module")?;
        report["metadata"]["modules"][name] = meta;
        report["modules"][name] = plan;
    }
    share_generators(&mut report["modules"]);
    Ok(report)
}
