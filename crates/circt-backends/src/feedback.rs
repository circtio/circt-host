//! A local projection treats child pins as sources. Before accepting a
//! deliberate hold, prove that no cycle can pass through those pins. If
//! bitwise support is inconclusive, ask CIRCT to inline a private copy for
//! exact hold checking. Ordinary compilation never enables this pipeline.
use crate::design::*;
use num_bigint::BigUint;
use std::collections::HashMap;

type Bit = (u32, u32);
struct Summary {
    inputs: Vec<Bit>,
    outputs: Vec<Vec<BigUint>>,
}
struct Graph<'a> {
    widths: HashMap<u32, u32>,
    producers: HashMap<u32, (&'a Operation, usize)>,
    inputs: Vec<Bit>,
    input_index: HashMap<Bit, u64>,
    outputs: Vec<u32>,
    roots: Vec<Bit>,
}
impl<'a> Graph<'a> {
    fn new(def: &'a Definition) -> Self {
        let mut widths = HashMap::new();
        let mut producers = HashMap::new();
        let mut inputs = Vec::new();
        let mut input_index = HashMap::new();
        let mut outputs = Vec::new();
        let mut roots = Vec::new();
        for (id, p) in def.inputs().enumerate() {
            let id = id as u32;
            widths.insert(id, p.width);
            for bit in 0..p.width {
                input_index.insert((id, bit), inputs.len() as u64);
                inputs.push((id, bit));
            }
        }
        for op in &def.operations {
            if op.name == "hw.output" {
                outputs.clone_from(&op.operands);
            }
            for (i, r) in op.results.iter().enumerate() {
                widths.insert(r.id, r.width.max(1));
                producers.insert(r.id, (op, i));
                if op.name == "hw.instance" {
                    roots.extend((0..r.width.max(1)).map(|bit| (r.id, bit)));
                }
            }
        }
        for &id in &outputs {
            roots.extend((0..widths[&id]).map(|bit| (id, bit)));
        }
        Self {
            widths,
            producers,
            inputs,
            input_index,
            outputs,
            roots,
        }
    }
    fn dependencies(
        &self,
        (id, mut bit): Bit,
        summaries: &HashMap<&str, Summary>,
    ) -> Res<Vec<Bit>> {
        let Some(&(op, index)) = self.producers.get(&id) else {
            return Ok(Vec::new());
        };
        let args = &op.operands;
        let all = |id: u32| (0..self.widths[&id]).map(move |lane| (id, lane));
        Ok(match op.name.as_str() {
            "hw.instance" => {
                let child = &summaries[op.attribute("moduleName")?];
                let mask = &child.outputs[index][bit as usize];
                let mut result = Vec::new();
                for (i, mut limb) in mask.iter_u64_digits().enumerate() {
                    while limb != 0 {
                        let (port, lane) = child.inputs[64 * i + limb.trailing_zeros() as usize];
                        result.push((args[port as usize], lane));
                        limb &= limb - 1;
                    }
                }
                result
            }
            _ if op.is_register() || op.name == "seq.firmem" => vec![],
            "seq.firmem.read_port" => {
                if self.producers[&args[0]].0.number("readLatency")? == 1 {
                    vec![]
                } else {
                    all(args[1])
                        .chain(args.get(3).copied().into_iter().flat_map(all))
                        .collect()
                }
            }
            "hw.wire" | "comb.and" | "comb.or" | "comb.xor" => {
                args.iter().map(|&x| (x, bit)).collect()
            }
            "comb.mux" => vec![(args[0], 0), (args[1], bit), (args[2], bit)],
            "comb.extract" => vec![(args[0], bit + op.number("lowBit")?)],
            "comb.replicate" => vec![(args[0], bit % self.widths[&args[0]])],
            "comb.concat" => {
                for &arg in args.iter().rev() {
                    let width = self.widths[&arg];
                    if bit < width {
                        return Ok(vec![(arg, bit)]);
                    }
                    bit -= width;
                }
                return Err("Invalid concat width".into());
            }
            _ => args.iter().copied().flat_map(all).collect(),
        })
    }

    // Iterative Kosaraju followed by support propagation in dependency order.
    fn analyze(self, summaries: &HashMap<&str, Summary>) -> Res<Option<Summary>> {
        let mut order = Vec::new();
        let mut users: HashMap<Bit, Vec<Bit>> = HashMap::new();
        let mut edges = HashMap::new();
        let mut stack = self
            .roots
            .iter()
            .copied()
            .map(|node| (node, false))
            .collect::<Vec<_>>();
        while let Some((node, finish)) = stack.pop() {
            if finish {
                order.push(node);
                continue;
            }
            if edges.contains_key(&node) {
                continue;
            }
            let deps = self.dependencies(node, summaries)?;
            stack.push((node, true));
            for &other in &deps {
                users.entry(other).or_default().push(node);
                stack.push((other, false));
            }
            edges.insert(node, deps);
        }
        let mut group = HashMap::new();
        let mut components = Vec::new();
        for node in order.into_iter().rev() {
            if group.contains_key(&node) {
                continue;
            }
            let id = components.len();
            let mut work = vec![node];
            let mut members = Vec::new();
            while let Some(next) = work.pop() {
                if group.contains_key(&next) {
                    continue;
                }
                group.insert(next, id);
                members.push(next);
                if let Some(adj) = users.remove(&next) {
                    work.extend(adj);
                }
            }
            components.push(members);
        }
        let mut support = vec![BigUint::default(); components.len()];
        for (i, members) in components.iter().enumerate().rev() {
            let mut mask = BigUint::default();
            for node in members {
                let adjacent = &edges[node];
                if (members.len() > 1 || adjacent.contains(node))
                    && self
                        .producers
                        .get(&node.0)
                        .is_some_and(|(op, _)| op.name == "hw.instance")
                {
                    return Ok(None);
                }
                if let Some(&bit) = self.input_index.get(node) {
                    mask.set_bit(bit, true);
                }
                for other in adjacent {
                    mask |= &support[group[other]];
                }
            }
            support[i] = mask;
        }
        let outputs = self
            .outputs
            .iter()
            .map(|&id| {
                (0..self.widths[&id])
                    .map(|bit| support[group[&(id, bit)]].clone())
                    .collect()
            })
            .collect();
        Ok(Some(Summary {
            inputs: self.inputs,
            outputs,
        }))
    }
}

impl Design {
    pub fn independent_feedback(&self) -> Res<bool> {
        let mut children = HashMap::new();
        for name in &self.order {
            let def = &self.definitions[name];
            if def.is_external() || def.ports.iter().any(|p| p.width == 0) {
                return Ok(false);
            }
            let Some(summary) = Graph::new(def).analyze(&children)? else {
                return Ok(false);
            };
            children.insert(name.as_str(), summary);
        }
        Ok(true)
    }
    pub fn validate_latches(&self) -> Res<()> {
        self.local_modules()?;
        if self.order.len() <= 1 || self.independent_feedback()? {
            return Ok(());
        }
        let mlir = self.tools().opt(
            self.bytecode(),
            &[
                "--hw-flatten-modules=hw-inline-all hw-inline-public hw-inline-with-state",
                "--mlir-print-debuginfo",
                "--mlir-disable-threading",
            ],
        )?;
        let flat = Self::from_mlir(self.tools(), &mlir, Some(self.top()))?;
        if flat.order.len() != 1 {
            return Err("Cannot validate feedback across unbound modules".into());
        }
        flat.local_modules()?;
        Ok(())
    }
}
