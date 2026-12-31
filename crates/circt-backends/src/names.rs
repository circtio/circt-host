//! Resolve probe, storage, and instance names once for simulation and debugging.
//! Reserve user labels before generating helpers, even in later instances.
use crate::design::*;
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct Scope {
    pub prefix: String,
    pub module: String,
    pub labels: IndexMap<String, String>,
    pub children: IndexMap<usize, usize>,
    pub storage: IndexMap<usize, String>,
    pub probes: IndexMap<usize, String>,
    pub state_outputs: HashMap<String, u32>,
}

#[derive(Default)]
pub(crate) struct Taken {
    names: HashSet<String>,
    suffixes: HashMap<String, usize>,
}
impl Taken {
    pub fn fresh(&mut self, prefix: &str, label: &str) -> String {
        let base = format!("{prefix}{label}");
        if self.names.insert(base.clone()) {
            return base;
        }
        let suffix = self.suffixes.entry(base.clone()).or_insert(1);
        loop {
            *suffix += 1;
            let name = format!("{base}_{suffix}");
            if self.names.insert(name.clone()) {
                return name;
            }
        }
    }
    pub fn reserved(&self, prefix: &str, label: &str) -> bool {
        self.names.contains(&format!("{prefix}{label}"))
    }
}

fn probe(op: &Operation) -> Option<&str> {
    let name = &op.origins.first()?.name;
    if !op.origins.iter().all(|x| x.name == *name) {
        return None;
    }
    let label = name.strip_prefix("rhdl.")?;
    if label.is_empty()
        || label.as_bytes()[0].is_ascii_digit()
        || !label
            .bytes()
            .all(|x| x == b'_' || x.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(label)
}

impl Scope {
    fn collect(&mut self, module: &Definition) {
        let mut candidates = IndexMap::new();
        let mut duplicates = Vec::new();
        for port in &module.ports {
            self.labels.insert(port.name.clone(), String::new());
        }
        for (i, op) in module.operations.iter().enumerate() {
            if op.results.len() != 1 || op.name == "hw.instance" {
                continue;
            }
            let result = &op.results[0];
            let probe = probe(op);
            let memory = result.depth > 0 || op.name == "seq.firmem";
            if let Some(label) = probe.filter(|_| !memory) {
                candidates
                    .entry(label)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(i));
            }
            let name = op.attribute("name").ok();
            let label = if memory {
                op.attribute("rhdl.memory")
                    .ok()
                    .or(name)
                    .unwrap_or_default()
                    .to_owned()
            } else if op.name == "hw.wire" {
                name.map(str::to_owned)
                    .unwrap_or_else(|| format!("wire_{}", result.id))
            } else if op.is_register() {
                probe
                    .filter(|p| {
                        name.and_then(|n| n.strip_suffix("_q")) == Some(*p)
                            && !self.labels.contains_key(*p)
                    })
                    .or(name)
                    .unwrap_or_default()
                    .to_owned()
            } else {
                continue;
            };
            if label.is_empty() {
                continue;
            }
            if self.labels.contains_key(&label) {
                duplicates.push((i, label));
            } else {
                self.storage.insert(i, label.clone());
                self.labels.insert(label, String::new());
            }
        }
        for (name, op) in candidates {
            if let Some(i) = op.filter(|_| !self.labels.contains_key(name)) {
                self.probes.insert(i, name.into());
                self.labels.insert(name.into(), String::new());
            }
        }
        let mut suffixes = HashMap::new();
        for (i, base) in duplicates {
            let suffix = suffixes.entry(base.clone()).or_insert(1usize);
            loop {
                *suffix += 1;
                let label = format!("{base}_{suffix}");
                if !self.labels.contains_key(&label) {
                    self.storage.insert(i, label.clone());
                    self.labels.insert(label, String::new());
                    break;
                }
            }
        }
    }

    // A directly connected child output can be the register's physical storage.
    // One result can fold into only one pin, never a slice or a second alias.
    fn fold(&mut self, module: &Definition) -> HashMap<String, String> {
        let mut aliases = HashMap::new();
        let Some(out) = module.operations.iter().find(|op| op.name == "hw.output") else {
            return aliases;
        };
        let mut regs = HashMap::new();
        for &i in self.storage.keys() {
            let op = &module.operations[i];
            if op.is_register() && op.results[0].depth == 0 {
                regs.insert(op.results[0].id, i);
            }
        }
        for (port, id) in module.outputs().zip(&out.operands) {
            let Some(&i) = regs.get(id) else { continue };
            let Ok(name) = module.operations[i].attribute("name") else {
                continue;
            };
            if name == port.name || name.strip_suffix("_q") == Some(&port.name) {
                self.state_outputs.insert(port.name.clone(), *id);
                aliases.insert(self.storage[&i].clone(), port.name.clone());
                regs.remove(id);
            }
        }
        aliases
    }
}

pub(crate) fn scopes(
    defs: &Definitions,
    top: &str,
    prefix: &str,
    local: bool,
) -> Res<(Vec<Scope>, Taken)> {
    let mut taken = Taken::default();
    let mut conflicts = Vec::new();
    let mut aliases = Vec::new();
    let mut scopes = vec![Scope {
        prefix: prefix.to_owned(),
        module: top.into(),
        ..Scope::default()
    }];
    let mut pending = vec![0];
    while let Some(index) = pending.pop() {
        let scope = &mut scopes[index];
        let module = defs
            .get(&scope.module)
            .ok_or_else(|| format!("Unknown module {}", scope.module))?;
        scope.collect(module);
        let folded = if local || scope.prefix.is_empty() {
            HashMap::new()
        } else {
            scope.fold(module)
        };
        for (label, name) in &mut scope.labels {
            if let Some(port) = folded.get(label) {
                aliases.push((index, label.clone(), port.clone()));
                continue;
            }
            *name = format!("{}{label}", scope.prefix);
            if !taken.names.insert(name.clone()) {
                conflicts.push((index, label.clone()));
            }
        }
        if local {
            continue;
        }
        let start = scopes.len();
        for (i, op) in module.instances() {
            let module = op.attribute("moduleName")?.to_owned();
            let prefix = format!(
                "{}{}__",
                scopes[index].prefix,
                op.attribute("instanceName")?
            );
            let next = scopes.len();
            scopes[index].children.insert(i, next);
            scopes.push(Scope {
                module,
                prefix,
                ..Scope::default()
            });
        }
        pending.extend((start..scopes.len()).rev());
    }
    for (i, label) in conflicts {
        let name = taken.fresh(&scopes[i].prefix, &label);
        scopes[i].labels.insert(label, name);
    }
    for (i, label, port) in aliases {
        let name = scopes[i].labels[&port].clone();
        scopes[i].labels.insert(label, name);
    }
    Ok((scopes, taken))
}
