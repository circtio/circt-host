//! Recover editable structure from a verified module-local hardware graph.
//! The plan indexes the input arena, appending only the new expressions
//! required for state updates. Identifier escaping and syntax are client work.
mod sequential;

use crate::Result;
use circt_projection::{Assignment, Binding, Direction, Expr, Id, Module, Net, Width};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Default, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hints {
    /// Some source formats supply register defaults separately from the process.
    pub register_resets: HashMap<String, String>,
    /// Raw module graphs can encode port names even for input connections.
    /// Verified projection uses expressions for inputs, signals for outputs.
    pub directions: HashMap<String, HashMap<String, Direction>>,
}

#[derive(Debug, Serialize)]
pub struct Route {
    pub instance: String,
    pub port: String,
    pub direction: Direction,
    pub signal: String,
}

#[derive(Debug, Serialize)]
pub struct Channels {
    pub address: String,
    pub enable: Option<String>,
    pub data: String,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub process: usize,
    pub assignments: IndexMap<String, Id>,
    pub reset_values: IndexMap<String, String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Plan {
    pub name: String,
    pub sequential: bool,
    pub memory: bool,
    pub behavior: bool,
    pub emit_behavior: bool,
    pub wires: Vec<Net>,
    pub routes: Vec<Route>,
    pub writes: Vec<Channels>,
    pub reads: Vec<Channels>,
    pub bridges: Vec<Assignment>,
    /// Indices of non-redundant assignments in the original module.
    pub assignments: Vec<usize>,
    pub missing_outputs: Vec<String>,
    pub groups: Vec<Group>,
    pub generated: Vec<Expr>,
    pub warnings: Vec<String>,
}

fn reserve(widths: &mut IndexMap<String, Width>, name: &str, width: Width) {
    let value = widths.entry(name.into()).or_insert(1);
    *value = (*value).max(width);
}

fn width(module: &Module, id: Id) -> Result<Width> {
    module
        .exprs
        .get(id)
        .map(Expr::width)
        .ok_or_else(|| format!("Unknown expression {id} in {}", module.name))
}

impl Plan {
    fn bridge(
        &mut self,
        widths: &mut IndexMap<String, Width>,
        name: String,
        expr: Id,
        width: Width,
    ) -> String {
        let mut label = name.clone();
        let mut suffix = 1;
        while widths.contains_key(&label) {
            suffix += 1;
            label = format!("{name}_{suffix}");
        }
        self.wires.push(Net {
            name: label.clone(),
            width,
        });
        self.bridges.push(Assignment::new(&label, expr));
        widths.insert(label.clone(), width);
        label
    }

    fn wire_instances(
        &mut self,
        module: &Module,
        hints: &Hints,
        widths: &mut IndexMap<String, Width>,
        driven: &mut HashSet<String>,
    ) -> Result<()> {
        for inst in &module.instances {
            let interface = hints.directions.get(&inst.name);
            for (port, binding) in &inst.connections {
                let hint = interface.and_then(|ports| ports.get(port)).copied();
                let (direction, signal) = match binding {
                    Binding::Signal(name) => (hint.unwrap_or(Direction::Out), name.clone()),
                    Binding::Value(id) => {
                        let bits = width(module, *id)?;
                        let direction = hint.unwrap_or(Direction::In);
                        let signal = match &module.exprs[*id] {
                            Expr::Signal(_, name) => name.clone(),
                            _ if direction == Direction::Out => {
                                self.warnings.push(format!(
                                    "Unsupported instance output connection for {}.{port}",
                                    inst.name
                                ));
                                continue;
                            }
                            _ => self.bridge(
                                widths,
                                format!("{}__{port}__bridge", inst.name),
                                *id,
                                bits,
                            ),
                        };
                        (direction, signal)
                    }
                };
                if direction == Direction::Out {
                    driven.insert(signal.clone());
                }
                self.routes.push(Route {
                    instance: inst.name.clone(),
                    port: port.clone(),
                    direction,
                    signal,
                });
            }
        }
        Ok(())
    }

    fn wire_memory(
        &mut self,
        module: &Module,
        widths: &mut IndexMap<String, Width>,
        driven: &mut HashSet<String>,
    ) -> Result<()> {
        for (index, port) in module.write_ports.iter().enumerate() {
            let name = &port.memory;
            let address = self.bridge(
                widths,
                format!("{name}__write_addr_{index}"),
                port.addr,
                width(module, port.addr)?,
            );
            let data = self.bridge(
                widths,
                format!("{name}__write_data_{index}"),
                port.data,
                width(module, port.data)?,
            );
            width(module, port.enable)?;
            let enable = Some(self.bridge(
                widths,
                format!("{name}__write_enable_{index}"),
                port.enable,
                1,
            ));
            self.writes.push(Channels {
                address,
                enable,
                data,
            });
        }
        for (index, port) in module.sync_read_ports.iter().enumerate() {
            let name = &port.memory;
            let address = self.bridge(
                widths,
                format!("{name}__read_addr_{index}"),
                port.addr,
                width(module, port.addr)?,
            );
            let enable = if let Some(id) = port.enable {
                width(module, id)?;
                Some(self.bridge(widths, format!("{name}__read_enable_{index}"), id, 1))
            } else {
                None
            };
            driven.insert(port.data.clone());
            self.reads.push(Channels {
                address,
                enable,
                data: port.data.clone(),
            });
        }
        Ok(())
    }
}

pub fn raise(module: &Module) -> Result<Plan> {
    with_hints(module, &Hints::default())
}

pub fn with_hints(module: &Module, hints: &Hints) -> Result<Plan> {
    let mut plan = Plan {
        name: module.name.clone(),
        sequential: !module.processes.is_empty(),
        memory: !module.memories.is_empty()
            || !module.write_ports.is_empty()
            || !module.sync_read_ports.is_empty(),
        ..Default::default()
    };
    let mut widths = IndexMap::new();
    for port in &module.ports {
        widths.insert(port.name.clone(), port.width);
    }
    for net in &module.nets {
        reserve(&mut widths, &net.name, net.width);
    }
    for reg in &module.regs {
        reserve(&mut widths, &reg.name, reg.width);
    }
    let mut inferred = IndexMap::new();
    let mut counts = HashMap::<&str, usize>::new();
    for assign in &module.assigns {
        *counts.entry(&assign.target).or_default() += 1;
        reserve(&mut inferred, &assign.target, width(module, assign.expr)?);
    }
    module.validate_expressions()?;
    for expr in &module.exprs {
        match expr {
            Expr::Signal(bits, name) => reserve(&mut inferred, name, *bits),
            Expr::MemoryRead(..) => plan.memory = true,
            _ => (),
        }
    }
    for inst in &module.instances {
        for binding in inst.connections.values() {
            if let Binding::Signal(signal) = binding {
                reserve(&mut inferred, signal, 1)
            }
        }
    }
    for (name, bits) in &inferred {
        if !widths.contains_key(name) {
            widths.insert(name.clone(), *bits);
        }
    }
    let mut driven = HashSet::new();
    plan.wire_instances(module, hints, &mut widths, &mut driven)?;
    plan.wire_memory(module, &mut widths, &mut driven)?;
    let declared: HashSet<_> = module
        .ports
        .iter()
        .map(|p| &p.name)
        .chain(module.regs.iter().map(|r| &r.name))
        .chain(module.nets.iter().map(|n| &n.name))
        .collect();
    plan.wires.extend(
        inferred
            .into_iter()
            .filter(|(name, _)| !declared.contains(name))
            .map(|(name, width)| Net { name, width }),
    );
    for (index, a) in module.assigns.iter().enumerate() {
        if counts[a.target.as_str()] > 1
            && matches!(&module.exprs[a.expr], Expr::Signal(_,name) if *name==a.target)
        {
            continue;
        }
        plan.assignments.push(index);
        driven.insert(a.target.clone());
    }
    let mut updates = sequential::Updates::new(module, &widths);
    for (idx, process) in module.processes.iter().enumerate() {
        if let Some(group) = updates.group(idx, process, hints)? {
            driven.extend(group.assignments.keys().cloned());
            plan.groups.push(group);
        }
    }
    plan.generated = updates.generated;
    plan.missing_outputs = module
        .ports
        .iter()
        .filter(|p| p.direction == Direction::Out && !driven.contains(&p.name))
        .map(|p| p.name.clone())
        .collect();
    plan.missing_outputs.sort();
    plan.emit_behavior = !plan.bridges.is_empty()
        || !plan.assignments.is_empty()
        || !plan.missing_outputs.is_empty();
    plan.behavior = plan.sequential || plan.emit_behavior;
    Ok(plan)
}
