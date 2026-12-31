use crate::{packed, state::State, *};
use indexmap::{IndexMap, IndexSet};
use num_bigint::{BigInt, BigUint, Sign};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

pub(crate) type Result<T> = std::result::Result<T, String>;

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
            port_reference(port)?;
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Annotation {
    class: String,
    target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[derive(Default)]
pub(crate) struct Metadata {
    pub annotations: Vec<Annotation>,
    pub files: IndexSet<String>,
    pub latches: Vec<String>,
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

fn field(raw: &str) -> Result<String> {
    if raw.is_empty()
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
    {
        return Err(format!("Invalid FIRRTL bundle field {raw:?}"));
    }
    if raw == "flip" || raw.starts_with(|c: char| c.is_ascii_digit() || c == '$') {
        Ok(format!("`{raw}`"))
    } else {
        Ok(raw.into())
    }
}

fn port_reference(port: &Port) -> Result<String> {
    match (&port.aggregate, &port.member) {
        (Some(group), Some(Member::Index(i))) => Ok(format!("{}[{i}]", sanitize(group)?)),
        (Some(group), Some(Member::Field(name))) => {
            Ok(format!("{}.{}", sanitize(group)?, field(name)?))
        }
        (None, None) => sanitize(&port.name),
        _ => Err(format!("Invalid aggregate for {}", port.name)),
    }
}

fn aggregate_type(module: &str, name: &str, ports: &[&Port]) -> Result<String> {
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
        return Ok(format!("UInt<{}>[{}]", first.width, ports.len()));
    }
    let mut fields = Vec::new();
    for p in ports {
        let Some(Member::Field(raw)) = &p.member else {
            return Err(format!("Inconsistent FIRRTL bundle {module}.{name}"));
        };
        let flip = if first.direction == p.direction {
            ""
        } else {
            "flip "
        };
        fields.push(format!("{flip}{}: UInt<{}>", field(raw)?, p.width));
    }
    Ok(format!("{{ {} }}", fields.join(", ")))
}

pub(crate) fn integer(value: &str) -> Result<BigInt> {
    value
        .parse::<BigInt>()
        .map_err(|_| format!("Invalid FIRRTL integer {value:?}"))
}

pub(crate) fn wrap(value: BigInt, bits: Width) -> Result<BigUint> {
    if !valid_width(bits) {
        return Err(format!("Invalid FIRRTL literal width {bits}"));
    }
    if value.sign() != Sign::Minus && value.bits() <= bits as u64 {
        return Ok(value.into_parts().1);
    }
    let mask = (BigInt::from(1u8) << bits) - 1u8;
    Ok((value & mask).into_parts().1)
}

pub(crate) struct Emitter<'a> {
    pub m: Module,
    top: &'a str,
    pub definitions: &'a IndexMap<String, Interface>,
    meta: &'a mut Metadata,
    pub lines: String,
    names: HashMap<String, String>,
    reserved: HashSet<String>,
    suffixes: HashMap<String, u32>,
    pub widths: IndexMap<String, Width>,
    ports: HashMap<String, String>,
    drivers: HashSet<String>,
    pub assigns: IndexMap<String, Id>,
    origins: HashMap<String, Origin>,
    instances: Vec<String>,
    pub state: IndexMap<String, State>,
    pub read_clocks: HashMap<Id, String>,
    pub read_data: HashMap<Id, String>,
    pub read_wires: HashMap<Id, String>,
    pub uses: Vec<usize>,
    pub texts: Vec<Option<String>>,
    pub expr_origins: HashMap<Id, Origin>,
}

impl<'a> Emitter<'a> {
    pub fn new(
        m: Module,
        top: &'a str,
        definitions: &'a IndexMap<String, Interface>,
        meta: &'a mut Metadata,
    ) -> Self {
        // Specialization and CSE can combine an output expression with a
        // subtree of another assignment. Give each result its own durable
        // source location on the port as well as on the FIRRTL connect.
        let origins = m
            .assigns
            .iter()
            .filter_map(|a| Some((a.target.clone(), a.origin.clone()?)))
            .collect();
        Self {
            m,
            top,
            definitions,
            meta,
            lines: String::new(),
            names: HashMap::new(),
            reserved: HashSet::new(),
            suffixes: HashMap::new(),
            widths: IndexMap::new(),
            ports: HashMap::new(),
            drivers: HashSet::new(),
            assigns: IndexMap::new(),
            origins,
            instances: Vec::new(),
            state: IndexMap::new(),
            read_clocks: HashMap::new(),
            read_data: HashMap::new(),
            read_wires: HashMap::new(),
            uses: Vec::new(),
            texts: Vec::new(),
            expr_origins: HashMap::new(),
        }
    }

    pub fn emit(mut self, body: &mut String) -> Result<()> {
        writeln!(&mut self.lines, "  public module {}:", self.m.name).unwrap();
        let start = self.lines.len();
        self.declare_ports()?;
        self.parameters()?;
        self.validate_graph()?;
        self.prepare_drivers()?;
        self.m.size_operands()?;
        self.prepare_state()?;
        self.prepare_assignments()?;
        packed::resolve(&mut self)?;
        let reads = self.index_values()?;
        let storage = self.prepare_memories(reads)?;
        self.declare_wires()?;
        self.declare_instances()?;
        self.declare_state()?;
        self.declare_memories(&storage)?;
        self.connect_instances()?;
        self.connect_wires()?;
        self.connect_state()?;
        self.connect_memories(&storage)?;
        if self.lines.len() == start {
            self.lines.push_str("    skip\n");
        }
        body.push_str(&self.lines);
        Ok(())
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

    pub fn loc(&mut self, origin: Option<&Origin>) -> String {
        Self::emit_loc(self.meta, origin)
    }

    fn emit_loc(meta: &mut Metadata, origin: Option<&Origin>) -> String {
        let Some((file, line)) = origin else {
            return String::new();
        };
        if *line == 0
            || file.is_empty()
            || file
                .chars()
                .any(|c| c.is_control() || matches!(c, '[' | ']' | '\\'))
        {
            return String::new();
        }
        meta.files.insert(file.clone());
        format!(" @[{file} {line}:1]")
    }

    pub fn preserve(&mut self, name: &str) -> String {
        let target = format!("~{}|{}>{name}", self.top, self.m.name);
        self.meta.annotations.push(Annotation {
            class: "firrtl.transforms.DontTouchAnnotation".into(),
            target: target.clone(),
            description: None,
        });
        target
    }

    pub fn attribute(&mut self, name: Option<&str>, description: String) {
        let target = match name {
            Some(name) => self.preserve(name),
            None => format!("~{}|{}", self.top, self.m.name),
        };
        self.meta.annotations.push(Annotation {
            class: "firrtl.AttributeAnnotation".into(),
            target,
            description: Some(description),
        });
    }

    pub fn preset(&mut self, name: &str, bits: u64, value: &BigUint) {
        self.attribute(Some(name), format!("circt_rb_preset_v1_{bits}_{value:x}"));
    }

    fn parameters(&mut self) -> Result<()> {
        for (name, raw) in std::mem::take(&mut self.m.parameters) {
            let value = integer(&raw)?;
            let neg = value.sign() == Sign::Minus;
            let width: Width = (value.bits() + u64::from(neg))
                .max(1)
                .try_into()
                .map_err(|_| "FIRRTL parameter too wide")?;
            let signed = if neg { "s" } else { "" };
            let packed = wrap(value, width)?;
            self.attribute(
                None,
                format!(
                    "circt_rb_param_v1_{signed}{width}_{packed:x}_{}",
                    sanitize(&name)?
                ),
            );
        }
        Ok(())
    }

    fn declare_ports(&mut self) -> Result<()> {
        let mut groups = IndexMap::<&str, Vec<&Port>>::new();
        for p in &self.m.ports {
            if let Some(g) = p.aggregate.as_deref() {
                groups.entry(g).or_default().push(p);
            }
        }
        for port in &self.m.ports {
            let raw = &port.name;
            let spelling = port_reference(port)?;
            self.ports.insert(raw.clone(), spelling.clone());
            self.names.insert(raw.clone(), spelling);
            self.widths.insert(raw.clone(), port.width);
            if port.direction == Direction::In {
                self.drivers.insert(raw.clone());
            }
            let (id, ty) = if let Some(group) = port.aggregate.as_deref() {
                let members = &groups[group];
                if members[0].name != *raw {
                    continue;
                }
                (
                    sanitize(group)?,
                    aggregate_type(&self.m.name, group, members)?,
                )
            } else {
                (raw.clone(), format!("UInt<{}>", port.width))
            };
            if !self.reserved.insert(id.clone()) {
                return Err(format!("Conflicting FIRRTL port {}.{id}", self.m.name));
            }
            let dir = if port.direction == Direction::Out {
                "output"
            } else {
                "input"
            };
            let loc = if port.direction == Direction::Out && port.aggregate.is_none() {
                Self::emit_loc(self.meta, self.origins.get(raw))
            } else {
                String::new()
            };
            writeln!(&mut self.lines, "    {dir} {id}: {ty}{loc}").unwrap();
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

    fn prepare_assignments(&mut self) -> Result<()> {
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
                self.meta.latches.push(format!("{}.{target}", self.m.name));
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
            let origin = self.origins.get(&raw).cloned();
            let loc = self.loc(origin.as_ref());
            writeln!(
                &mut self.lines,
                "    wire {}: UInt<{bits}>{loc}",
                self.names[&raw]
            )
            .unwrap();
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
            let id = self.fresh(&self.m.instances[i].name.clone())?;
            writeln!(
                &mut self.lines,
                "    inst {id} of {}",
                sanitize(&self.m.instances[i].module_name)?
            )
            .unwrap();
            self.instances.push(id);
        }
        Ok(())
    }

    fn connect_instances(&mut self) -> Result<()> {
        // Detached here because resolving operands may introduce temporary
        // nodes on the current module.
        for (instance, id) in std::mem::take(&mut self.m.instances)
            .into_iter()
            .zip(std::mem::take(&mut self.instances))
        {
            let child = &self.definitions[&instance.module_name];
            for port in child.ports.values() {
                let pin = format!("{id}.{}", port_reference(port)?);
                let binding = instance.connections.get(&port.name);
                if port.direction == Direction::Out {
                    if let Some(Binding::Signal(target)) = binding {
                        let value = if child.clocks.contains(&port.name) {
                            format!("asUInt({pin})")
                        } else {
                            pin
                        };
                        let rhs = crate::expr::resize(value, port.width, self.width(target)?)?;
                        writeln!(&mut self.lines, "    connect {}, {rhs}", self.names[target])
                            .unwrap();
                    }
                } else {
                    let rhs = match binding {
                        None => crate::expr::literal(
                            port.default.as_deref().unwrap_or("0"),
                            port.width,
                        )?,
                        Some(Binding::Signal(source)) => self.signal(source, port.width)?,
                        Some(Binding::Value(id)) => self.resized(*id, port.width)?,
                    };
                    if child.clocks.contains(&port.name) {
                        writeln!(&mut self.lines, "    connect {pin}, asClock({rhs})").unwrap();
                    } else {
                        writeln!(&mut self.lines, "    connect {pin}, {rhs}").unwrap();
                    }
                }
            }
        }
        Ok(())
    }

    fn connect_wires(&mut self) -> Result<()> {
        for i in 0..self.widths.len() {
            let (raw, bits) = self.widths.get_index(i).unwrap();
            if self.state.contains_key(raw) {
                if let Some(output) = self.ports.get(raw) {
                    writeln!(&mut self.lines, "    connect {output}, {}", self.names[raw]).unwrap();
                }
            }
            if self.drivers.contains(raw) {
                continue;
            }
            let (raw, bits) = (raw.clone(), *bits);
            let rhs = if let Some(id) = self.assigns.get(&raw) {
                self.resized(*id, bits)?
            } else {
                crate::expr::literal("0", bits)?
            };
            let origin = self.origins.get(&raw).cloned();
            let loc = self.loc(origin.as_ref());
            writeln!(
                &mut self.lines,
                "    connect {}, {rhs}{loc}",
                self.names[&raw]
            )
            .unwrap();
        }
        Ok(())
    }

    pub fn origin(&self, name: &str) -> Option<Origin> {
        self.origins.get(name).cloned()
    }
}
