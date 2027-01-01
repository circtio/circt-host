//! Normalize the original expression arena to the ordered typed graph.
//! No FIRRTL text is assembled here. Named signals may refer forward,
//! so declarations precede expression lowering and ordered connections.
use crate::common::Result;
use crate::typed::{self, Action, Annotation, Field, Operation, Type};
use crate::{packed, state::State, *};
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub(crate) fn uint(width: Width) -> Type {
    Type::Uint { width: Some(width) }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Interface {
    pub name: String,
    #[serde(default)]
    pub ports: IndexMap<String, Port>,
    #[serde(default)]
    pub buffers: IndexMap<String, String>,
    // Fixed imported interfaces may contain physical clocks. Ordinary
    // frontend pins are integers, including their clock and reset pins.
    #[serde(skip)]
    pub clocks: HashSet<String>,
}

impl Interface {
    // Summaries cross a foreign boundary between batches. Check both
    // identifiers and direction before using them as lookup keys.
    pub fn validate(&self) -> Result<()> {
        check_names(std::iter::once(self.name.as_str()), "dependency")?;
        check_names(self.ports.keys().map(String::as_str), "dependency port")?;
        for (key, port) in &self.ports {
            if key != &port.name || !valid_width(port.width) {
                return Err(format!("Invalid interface port {}.{key}", self.name));
            }
            validate_member(port)?;
        }
        for (output, input) in &self.buffers {
            if !matches!((self.ports.get(output), self.ports.get(input)),
                (Some(a), Some(b)) if a.direction == Direction::Out
                    && b.direction == Direction::In && a.width == b.width)
            {
                return Err(format!("Invalid interface buffer {}.{output}", self.name));
            }
        }
        Ok(())
    }

    pub fn new(module: &Module) -> Result<Self> {
        check_names(
            module.ports.iter().map(|p| p.name.as_str()),
            &format!("port in {}", module.name),
        )?;
        let mut ports = IndexMap::new();
        for port in &module.ports {
            if !valid_width(port.width) {
                return Err(format!("Invalid width for {}.{}", module.name, port.name));
            }
            ports.insert(port.name.clone(), port.clone());
        }
        Ok(Self {
            name: module.name.clone(),
            buffers: packed::buffer_outputs(module, &ports),
            clocks: HashSet::new(),
            ports,
        })
    }
}

fn sanitize(raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err("Empty FIRRTL identifier".into());
    }
    let mut result = String::with_capacity(raw.len());
    if raw.starts_with(|c: char| c.is_ascii_digit() || c == '$') {
        result.push('_');
    }
    result.extend(raw.chars().map(|c| {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '$') {
            c
        } else {
            '_'
        }
    }));
    Ok(result)
}

pub(crate) fn check_names<'a>(names: impl Iterator<Item = &'a str>, kind: &str) -> Result<()> {
    let mut seen = HashMap::new();
    let mut invalid = None;
    for raw in names {
        let id = sanitize(raw)?;
        if raw != id && invalid.is_none() {
            invalid = Some(raw);
        }
        if let Some(prev) = seen.insert(id, raw) {
            if prev == raw {
                return Err(format!("Duplicate FIRRTL {kind} name {raw}"));
            }
            return Err(format!("Conflicting FIRRTL {kind} names {prev} and {raw}"));
        }
    }
    if let Some(raw) = invalid {
        return Err(format!("Invalid FIRRTL {kind} name {raw:?}"));
    }
    Ok(())
}

fn validate_member(port: &Port) -> Result<()> {
    match (&port.aggregate, &port.member) {
        (None, None) => (),
        (Some(group), Some(member)) => {
            sanitize(group)?;
            match member {
                Member::Index(index) => {
                    u32::try_from(*index).map_err(|_| "Vector index too large")?;
                }
                Member::Field(name) => {
                    typed::field_name(name)?;
                }
            }
        }
        _ => return Err(format!("Invalid aggregate for {}", port.name)),
    }
    Ok(())
}

fn aggregate_type(module: &str, name: &str, ports: &[&Port]) -> Result<Type> {
    let first = ports[0];
    if matches!(first.member, Some(Member::Index(_))) {
        for (i, p) in ports.iter().enumerate() {
            if !matches!(p.member, Some(Member::Index(j)) if i == j)
                || p.width != first.width
                || p.direction != first.direction
            {
                return Err(format!("Inconsistent FIRRTL vector {module}.{name}"));
            }
        }
        return Ok(Type::Vec {
            length: u32::try_from(ports.len()).map_err(|_| "Vector too long")?,
            element: Box::new(uint(first.width)),
        });
    }
    let mut fields = Vec::with_capacity(ports.len());
    for p in ports {
        let Some(Member::Field(field)) = &p.member else {
            return Err(format!("Inconsistent FIRRTL bundle {module}.{name}"));
        };
        fields.push(Field {
            name: field.clone(),
            ty: uint(p.width),
            flip: first.direction != p.direction,
        });
    }
    Ok(Type::Bundle { fields })
}

pub(crate) struct Adapter<'a> {
    pub m: Module,
    pub definitions: &'a IndexMap<String, Interface>,
    pub graph: typed::Module,
    names: HashMap<String, String>,
    reserved: HashSet<String>,
    suffixes: HashMap<String, u32>,
    pub widths: IndexMap<String, Width>,
    ports: HashMap<String, Id>,
    pub signals: HashMap<String, Id>,
    drivers: HashSet<String>,
    pub assigns: IndexMap<String, Id>,
    origins: HashMap<String, Origin>,
    instances: Vec<Id>,
    pub state: IndexMap<String, State>,
    pub read_clocks: HashMap<Id, String>,
    pub read_data: HashMap<Id, Id>,
    pub values: Vec<Option<Id>>,
}

impl<'a> Adapter<'a> {
    pub fn new(m: Module, definitions: &'a IndexMap<String, Interface>) -> Self {
        // Give each source assignment a durable location even if its
        // expression is shared or folded during optimization.
        let origins = m
            .assigns
            .iter()
            .filter_map(|a| {
                Some((
                    a.target.clone(),
                    a.origin.clone().filter(typed::valid_origin)?,
                ))
            })
            .collect();
        Self {
            graph: typed::Module {
                name: m.name.clone(),
                public: true,
                ..Default::default()
            },
            m,
            definitions,
            names: HashMap::new(),
            reserved: HashSet::new(),
            suffixes: HashMap::new(),
            widths: IndexMap::new(),
            ports: HashMap::new(),
            signals: HashMap::new(),
            drivers: HashSet::new(),
            assigns: IndexMap::new(),
            origins,
            instances: Vec::new(),
            state: IndexMap::new(),
            read_clocks: HashMap::new(),
            read_data: HashMap::new(),
            values: Vec::new(),
        }
    }

    pub fn normalize(mut self, latches: &mut Vec<String>) -> Result<typed::Module> {
        self.declare_ports()?;
        for (name, value) in std::mem::take(&mut self.m.parameters) {
            self.graph.annotations.push(Annotation::Parameter {
                name: sanitize(&name)?,
                value,
            });
        }
        self.validate_graph()?;
        self.prepare_drivers()?;
        self.m.size_operands()?;
        self.prepare_state()?;
        self.prepare_assignments(latches)?;
        packed::resolve(&mut self)?;
        let reads = self.index_values()?;
        let mut storage = self.prepare_memories(reads)?;
        self.declare_wires()?;
        self.declare_instances()?;
        self.declare_state()?;
        self.declare_memories(&storage)?;
        self.connect_instances()?;
        self.connect_wires()?;
        self.connect_state()?;
        self.connect_memories(&mut storage)?;
        Ok(self.graph)
    }

    pub fn item(&mut self, operation: Operation, loc: Option<Origin>) -> Id {
        let id = self.graph.items.len();
        self.graph.items.push(typed::Item {
            operation,
            loc: loc.filter(typed::valid_origin),
        });
        id
    }

    pub fn connect(&mut self, dst: Id, src: Id, loc: Option<Origin>) {
        self.graph.body.push(typed::Statement {
            loc: loc.filter(typed::valid_origin),
            action: Action::Connect { dst, src },
        });
    }

    pub fn raw_signal(&self, raw: &str) -> Result<Id> {
        self.signals
            .get(raw)
            .copied()
            .ok_or_else(|| format!("Unresolved signal {raw:?} in {}", self.m.name))
    }

    pub fn width(&self, name: &str) -> Result<Width> {
        self.widths
            .get(name)
            .copied()
            .ok_or_else(|| format!("Unresolved signal {name:?} in {}", self.m.name))
    }

    pub fn name(&self, raw: &str) -> Result<&str> {
        self.names
            .get(raw)
            .map(String::as_str)
            .ok_or_else(|| format!("Unresolved signal {raw:?} in {}", self.m.name))
    }

    pub fn fresh(&mut self, hint: &str) -> Result<String> {
        let base = sanitize(hint)?;
        let mut id = base.clone();
        while !self.reserved.insert(id.clone()) {
            let suffix = self.suffixes.entry(base.clone()).or_insert(1);
            *suffix += 1;
            id = format!("{base}_{suffix}");
        }
        Ok(id)
    }

    pub fn preserve(&mut self, name: &str) {
        self.graph.annotations.push(Annotation::DontTouch {
            signal: name.into(),
        });
    }

    pub fn attribute(&mut self, name: &str, value: String) {
        self.preserve(name);
        self.graph.annotations.push(Annotation::Attribute {
            signal: name.into(),
            value,
        });
    }

    fn member(&mut self, arg: Id, member: &Option<Member>) -> Result<Id> {
        let op = match member {
            Some(Member::Index(index)) => Operation::At {
                arg,
                index: u32::try_from(*index).map_err(|_| "Vector index too large")?,
            },
            Some(Member::Field(name)) => Operation::Field {
                arg,
                name: name.clone(),
            },
            None => return Ok(arg),
        };
        Ok(self.item(op, None))
    }

    fn declare_ports(&mut self) -> Result<()> {
        let ports = std::mem::take(&mut self.m.ports);
        let mut groups = IndexMap::<&str, Vec<&Port>>::new();
        for p in &ports {
            validate_member(p)?;
            if let Some(g) = p.aggregate.as_deref() {
                groups.entry(g).or_default().push(p);
            }
        }
        let mut aggregate_ids = HashMap::new();
        for port in &ports {
            let raw = &port.name;
            self.widths.insert(raw.clone(), port.width);
            if port.direction == Direction::In {
                self.drivers.insert(raw.clone());
            }
            let base = if let Some(id) = port.aggregate.as_ref().and_then(|g| aggregate_ids.get(g))
            {
                *id
            } else {
                let (name, ty) = match port.aggregate.as_deref() {
                    Some(group) => (
                        sanitize(group)?,
                        aggregate_type(&self.m.name, group, &groups[group])?,
                    ),
                    None => (raw.clone(), uint(port.width)),
                };
                if !self.reserved.insert(name.clone()) {
                    return Err(format!("Conflicting FIRRTL port {}.{name}", self.m.name));
                }
                let loc = if port.direction == Direction::Out && port.aggregate.is_none() {
                    self.origin(raw)
                } else {
                    None
                };
                let op = if port.direction == Direction::Out {
                    Operation::Output { name, r#type: ty }
                } else {
                    Operation::Input { name, r#type: ty }
                };
                let id = self.item(op, loc);
                if let Some(group) = &port.aggregate {
                    aggregate_ids.insert(group.clone(), id);
                }
                id
            };
            let signal = self.member(base, &port.member)?;
            self.ports.insert(raw.clone(), signal);
            self.signals.insert(raw.clone(), signal);
        }
        Ok(())
    }

    fn prepare_drivers(&mut self) -> Result<()> {
        for net in &self.m.nets {
            self.widths.entry(net.name.clone()).or_insert(net.width);
        }
        for reg in &self.m.regs {
            self.widths.entry(reg.name.clone()).or_insert(reg.width);
        }
        for assignment in &self.m.assigns {
            self.widths
                .entry(assignment.target.clone())
                .or_insert(self.m.exprs[assignment.expr].width());
        }
        let mut aliases = IndexSet::new();
        for instance in &self.m.instances {
            let child = self.definitions.get(&instance.module_name).ok_or_else(|| {
                format!(
                    "Missing definition {} in {}",
                    instance.module_name, self.m.name
                )
            })?;
            for (pin, signal) in &instance.connections {
                let port = child
                    .ports
                    .get(pin)
                    .ok_or_else(|| format!("Unknown port {}.{pin}", instance.module_name))?;
                if port.direction != Direction::Out {
                    continue;
                }
                let Binding::Signal(target) = signal else {
                    return Err(format!("Output {}.{pin} expects a signal", instance.name));
                };
                if target == &format!("{}__{pin}", instance.name)
                    && !self.ports.contains_key(target)
                {
                    aliases.insert(target.clone());
                }
                self.drivers.insert(target.clone());
                self.widths.entry(target.clone()).or_insert(port.width);
            }
        }
        for name in aliases {
            let id = self.fresh(&format!("_{name}"))?;
            self.names.insert(name, id);
        }
        if let Some((name, _)) = self.widths.iter().find(|(_, w)| !valid_width(**w)) {
            return Err(format!("Invalid width for {}.{name}", self.m.name));
        }
        Ok(())
    }

    fn prepare_assignments(&mut self, latches: &mut Vec<String>) -> Result<()> {
        self.drivers.extend(self.state.keys().cloned());
        let mut groups = IndexMap::<String, Vec<Id>>::new();
        for assignment in std::mem::take(&mut self.m.assigns) {
            if !self.drivers.contains(&assignment.target) {
                groups
                    .entry(assignment.target)
                    .or_default()
                    .push(assignment.expr);
            }
        }
        for (target, values) in groups {
            let id = self.preferred_driver(&target, values)?;
            let mut value = id;
            while let Expr::Resize(_, arg) = self.m.exprs[value] {
                value = arg;
            }
            let gate =
                matches!(&self.m.exprs[value], Expr::Binary(1, op, ..) if op == "&" || op == "|");
            if (gate || matches!(self.m.exprs[value], Expr::Mux(..)))
                && self.references(value, &target)
            {
                latches.push(format!("{}.{target}", self.m.name));
            }
            self.assigns.insert(target, id);
        }
        Ok(())
    }

    fn declare_wires(&mut self) -> Result<()> {
        for i in 0..self.widths.len() {
            let (raw, bits) = self.widths.get_index(i).unwrap();
            if self.ports.contains_key(raw) || self.state.contains_key(raw) {
                continue;
            }
            let (raw, bits) = (raw.clone(), *bits);
            if !self.names.contains_key(&raw) {
                let id = self.fresh(&raw)?;
                self.names.insert(raw.clone(), id);
            }
            let op = Operation::Wire {
                name: self.names[&raw].clone(),
                r#type: uint(bits),
            };
            let signal = self.item(op, self.origin(&raw));
            self.signals.insert(raw, signal);
        }
        for i in 0..self.state.len() {
            let raw = self.state.get_index(i).unwrap().0.clone();
            if self.ports.contains_key(&raw) {
                let id = self.fresh(&format!("{raw}_q"))?;
                self.names.insert(raw, id);
            } else if !self.names.contains_key(&raw) {
                let id = self.fresh(&raw)?;
                self.names.insert(raw, id);
            }
        }
        Ok(())
    }

    fn declare_instances(&mut self) -> Result<()> {
        for i in 0..self.m.instances.len() {
            let name = self.fresh(&self.m.instances[i].name.clone())?;
            let module = self.m.instances[i].module_name.clone();
            let id = self.item(Operation::Instance { name, module }, None);
            self.instances.push(id);
        }
        Ok(())
    }

    fn connect_instances(&mut self) -> Result<()> {
        for (instance, id) in std::mem::take(&mut self.m.instances)
            .into_iter()
            .zip(std::mem::take(&mut self.instances))
        {
            let child = &self.definitions[&instance.module_name];
            let mut bases = HashMap::new();
            for port in child.ports.values() {
                let binding = instance.connections.get(&port.name);
                if port.direction == Direction::Out && binding.is_none() {
                    continue;
                }
                let name = match &port.aggregate {
                    Some(group) => sanitize(group)?,
                    None => port.name.clone(),
                };
                let base = *bases
                    .entry(name.clone())
                    .or_insert_with(|| self.item(Operation::Field { arg: id, name }, None));
                let pin = self.member(base, &port.member)?;
                let is_clock = child.clocks.contains(&port.name);
                if port.direction == Direction::Out {
                    if let Some(Binding::Signal(target)) = binding {
                        let value = if is_clock {
                            self.prim("asUInt", vec![pin], vec![])
                        } else {
                            pin
                        };
                        let rhs = self.resize(value, port.width, self.width(target)?)?;
                        self.connect(self.raw_signal(target)?, rhs, None);
                    }
                } else {
                    let value = match binding {
                        None => self.literal(port.default.as_deref().unwrap_or("0"), port.width)?,
                        Some(Binding::Signal(source)) => self.signal(source, port.width)?,
                        Some(Binding::Value(id)) => self.resized(*id, port.width)?,
                    };
                    let rhs = if is_clock {
                        self.prim("asClock", vec![value], vec![])
                    } else {
                        value
                    };
                    self.connect(pin, rhs, None);
                }
            }
        }
        Ok(())
    }

    fn connect_wires(&mut self) -> Result<()> {
        for i in 0..self.widths.len() {
            let (raw, bits) = self.widths.get_index(i).unwrap();
            if self.state.contains_key(raw) {
                if let Some(&output) = self.ports.get(raw) {
                    self.connect(output, self.raw_signal(raw)?, None);
                }
                continue;
            }
            if self.drivers.contains(raw) {
                continue;
            }
            let (raw, bits) = (raw.clone(), *bits);
            let rhs = if let Some(id) = self.assigns.get(&raw) {
                self.resized(*id, bits)?
            } else {
                self.literal("0", bits)?
            };
            self.connect(self.raw_signal(&raw)?, rhs, self.origin(&raw));
        }
        Ok(())
    }

    pub fn origin(&self, name: &str) -> Option<Origin> {
        self.origins.get(name).cloned()
    }
}
