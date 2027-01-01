//! A process computes all next values from the same old state. Missing
//! conditional assignments retain a previous assignment in that process,
//! or the old signal if the process has not written it yet.
use crate::common::{integer, wrap, Result};
use crate::normalize::{uint, Adapter};
use crate::typed::Operation;
use crate::{Expr, Id, Origin, Process, ResetKind, Statement, Width};
use indexmap::{IndexMap, IndexSet};
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
struct Reset {
    name: String,
    kind: ResetKind,
    active_low: bool,
    value: String,
}

#[derive(Clone)]
pub(crate) struct State {
    pub value: Id,
    width: Width,
    clock: String,
    reset: Option<Reset>,
    origin: Option<Origin>,
    preset: Option<String>,
}

impl Adapter<'_> {
    pub fn prepare_state(&mut self) -> Result<()> {
        let mut presets = HashMap::new();
        for register in std::mem::take(&mut self.m.regs) {
            if let Some(preset) = register.preset {
                presets.insert(register.name, preset);
            }
        }
        for process in std::mem::take(&mut self.m.processes) {
            let mut origins = HashMap::new();
            let updates = self.state_values(&process.statements, &mut origins, &IndexMap::new())?;
            for (name, value) in updates {
                let origin = origins.remove(&name);
                let preset = presets.remove(&name);
                self.add_state(name, value, &process, origin, preset)?;
            }
        }
        for read in std::mem::take(&mut self.m.sync_read_ports) {
            let width = self.width(&read.data)?;
            let mut value = self.m.expr(Expr::MemoryRead(width, read.memory, read.addr));
            self.read_clocks.insert(value, read.clock.clone());
            if let Some(enable) = read.enable {
                let hold = self.m.expr(Expr::Signal(width, read.data.clone()));
                value = self.m.expr(Expr::Mux(width, enable, value, hold));
            }
            let process = Process {
                clock: Some(read.clock),
                ..Default::default()
            };
            let preset = presets.remove(&read.data);
            self.add_state(read.data, value, &process, None, preset)?;
        }
        Ok(())
    }

    fn add_state(
        &mut self,
        name: String,
        mut value: Id,
        process: &Process,
        origin: Option<Origin>,
        preset: Option<String>,
    ) -> Result<()> {
        if self.state.contains_key(&name) {
            return Err(format!(
                "Multiple clocked drivers of {}.{name}",
                self.m.name
            ));
        }
        let width = self.width(&name)?;
        let clock = process.clock.clone().unwrap_or_else(|| "clk".into());
        let reset = process
            .reset
            .as_ref()
            .zip(process.reset_values.get(&name))
            .map(|(name, raw)| Reset {
                name: name.clone(),
                kind: process.reset_kind,
                active_low: process.reset_active_low,
                value: raw.clone(),
            });
        if let Some(reset) = &reset {
            value = self.without_reset_guard(value, width, reset)?;
        }
        self.state.insert(
            name,
            State {
                value,
                width,
                clock,
                reset,
                origin,
                preset,
            },
        );
        Ok(())
    }

    fn state_values(
        &mut self,
        statements: &[Statement],
        origins: &mut HashMap<String, Origin>,
        prior: &IndexMap<String, Id>,
    ) -> Result<IndexMap<String, Id>> {
        let mut updates = IndexMap::new();
        for stmt in statements {
            match stmt {
                Statement::Assign(a) => {
                    updates.insert(a.target.clone(), a.expr);
                    if let Some(origin) = &a.origin {
                        origins.insert(a.target.clone(), origin.clone());
                    }
                }
                Statement::When { condition, yes, no } => {
                    let mut before = prior.clone();
                    before.extend(updates.clone());
                    let yes = self.state_values(yes, origins, &before)?;
                    let no = self.state_values(no, origins, &before)?;
                    let targets: IndexSet<_> = yes.keys().chain(no.keys()).collect();
                    for name in targets {
                        let width = self.width(name)?;
                        let hold = before
                            .get(name)
                            .copied()
                            .unwrap_or_else(|| self.m.expr(Expr::Signal(width, name.clone())));
                        let t = yes.get(name).copied().unwrap_or(hold);
                        let f = no.get(name).copied().unwrap_or(hold);
                        let value = self.m.expr(Expr::Mux(width, *condition, t, f));
                        updates.insert(name.clone(), value);
                    }
                }
            }
        }
        Ok(updates)
    }

    // A frontend may have kept its reset assignment in the process. Remove
    // exactly that mux, preserving enables and unrelated synchronous clears.
    fn without_reset_guard(&self, id: Id, width: Width, reset: &Reset) -> Result<Id> {
        let arena = &self.m.exprs;
        let Expr::Mux(bits, mut guard, yes, no) = arena[id] else {
            return Ok(id);
        };
        if bits != width {
            return Ok(id);
        }
        let mut low = reset.active_low;
        if let Expr::Binary(1, op, a, b) = &arena[guard] {
            if op == "^" {
                let (signal, mask) = if matches!(arena[*a], Expr::Literal(..)) {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                if let Expr::Literal(_, raw) = &arena[mask] {
                    if matches!(arena[signal], Expr::Signal(..)) && integer(raw)?.bit(0) {
                        guard = signal;
                        low = !low;
                    }
                }
            }
        }
        if !matches!(&arena[guard], Expr::Signal(_, name) if name == &reset.name) {
            return Ok(id);
        }
        let (clear, data) = if low { (no, yes) } else { (yes, no) };
        if let Expr::Literal(w, raw) = &arena[clear] {
            if *w == width && wrap(integer(raw)?, width)? == wrap(integer(&reset.value)?, width)? {
                return Ok(data);
            }
        }
        Ok(id)
    }

    pub fn clock(&mut self, raw: &str) -> Result<Id> {
        let bit = self.signal(raw, 1)?;
        Ok(self.prim("asClock", vec![bit], vec![]))
    }

    // Controls can themselves be registers declared later. Walk those
    // dependencies first. A backward edge reads the old state through a
    // forward wire, including a self-referential synchronous reset.
    pub fn declare_state(&mut self) -> Result<()> {
        let mut done = HashSet::new();
        let mut active = HashSet::new();
        let mut forward = IndexMap::new();
        for i in 0..self.state.len() {
            let mut stack = vec![(self.state.get_index(i).unwrap().0.clone(), false)];
            while let Some((name, exit)) = stack.pop() {
                if done.contains(&name) {
                    continue;
                }
                let Some(state) = self.state.get(&name) else {
                    continue;
                };
                if !exit {
                    if !active.insert(name.clone()) {
                        if !forward.contains_key(&name) {
                            let op = Operation::Wire {
                                name: self.fresh(&format!("_{name}_ctrl"))?,
                                r#type: uint(1),
                            };
                            let wire = self.item(op, None);
                            forward.insert(name, wire);
                        }
                    } else {
                        stack.push((name, true));
                        if let Some(reset) = &state.reset {
                            stack.push((reset.name.clone(), false));
                        }
                        stack.push((state.clock.clone(), false));
                    }
                    continue;
                }
                let state = state.clone();
                let control = |adapter: &mut Self, raw: &str| -> Result<Id> {
                    if active.contains(raw) {
                        forward
                            .get(raw)
                            .copied()
                            .ok_or_else(|| format!("Missing forward control for {raw}"))
                    } else {
                        adapter.signal(raw, 1)
                    }
                };
                let reg = self.name(&name)?.to_owned();
                let bits = state.width;
                let clock = control(self, &state.clock)?;
                let clock = self.prim("asClock", vec![clock], vec![]);
                let (reset, init) = if let Some(reset) = &state.reset {
                    let mut guard = control(self, &reset.name)?;
                    if reset.active_low {
                        guard = self.prim("not", vec![guard], vec![]);
                    }
                    if reset.kind == ResetKind::Async {
                        guard = self.prim("asAsyncReset", vec![guard], vec![]);
                    }
                    (Some(guard), Some(self.literal(&reset.value, bits)?))
                } else {
                    (None, None)
                };
                let preset = if let Some(preset) = &state.preset {
                    Some(vec![wrap(integer(preset)?, bits)?.to_string()])
                } else {
                    self.preserve(&reg);
                    None
                };
                let id = self.item(
                    Operation::Reg {
                        name: reg,
                        r#type: uint(bits),
                        clock,
                        reset,
                        init,
                        preset,
                    },
                    state.origin,
                );
                self.signals.insert(name.clone(), id);
                active.remove(&name);
                done.insert(name);
            }
        }
        for (name, id) in forward {
            let data = self.signal(&name, 1)?;
            self.connect(id, data, None);
        }
        Ok(())
    }

    pub fn connect_state(&mut self) -> Result<()> {
        for (target, state) in std::mem::take(&mut self.state) {
            let data = self.resized(state.value, state.width)?;
            self.connect(self.raw_signal(&target)?, data, state.origin);
        }
        Ok(())
    }
}
