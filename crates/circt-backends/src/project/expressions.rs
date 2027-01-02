use super::*;
use std::collections::HashSet;

enum Action {
    Need(Key),
    Build(Key, Vec<Key>),
}
const PREDICATES: [&str; 12] = [
    "==", "!=", "slt", "sle", "sgt", "sge", "<", "<=", ">", ">=", "==", "!=",
];
fn binary(name: &str) -> Option<&'static str> {
    Some(match name {
        "comb.add" => "+",
        "comb.sub" => "-",
        "comb.mul" => "*",
        "comb.divu" => "/",
        "comb.divs" => "divs",
        "comb.modu" => "%",
        "comb.mods" => "mods",
        "comb.and" => "&",
        "comb.or" => "|",
        "comb.xor" | "arith.xori" => "^",
        "comb.shl" => "<<",
        "comb.shru" => ">>",
        "comb.shrs" => ">>>",
        _ => return None,
    })
}
impl<'a> Frame<'a> {
    pub(super) fn bit(&mut self, id: u32) -> Res<Id> {
        self.value(id)?.bit()
    }
    fn producer(&self, id: u32) -> Res<(usize, &'a Operation)> {
        let &i = self
            .here
            .producers
            .get(&id)
            .ok_or_else(|| format!("Missing producer {id} in {}", self.here.def.name()))?;
        Ok((i, &self.here.def.operations[i]))
    }
    pub(super) fn value(&mut self, id: u32) -> Res<Data> {
        if let Some(data) = self.here.values.get(&Key::Value(id)) {
            return Ok(*data);
        }
        let mut pending = vec![Action::Need(Key::Value(id))];
        let mut path = IndexMap::new();
        while let Some(action) = pending.pop() {
            match action {
                Action::Need(key) => {
                    // A previous hold arm may have allocated a temporary
                    // wire. Validate every back edge before using that wire.
                    if let Some(at) = path.get_index_of(&key) {
                        self.feedback(&path, at)?;
                        continue;
                    }
                    if self.here.values.contains_key(&key) {
                        continue;
                    }
                    let args = match key {
                        Key::Value(id) => {
                            let (_, op) = self.producer(id)?;
                            if op.regions != 0 || op.results.len() != 1 {
                                return Err(
                                    self.unsupported(op, "nested regions or multiple results")
                                );
                            }
                            if op.name == "comb.extract" {
                                vec![Key::Slice(
                                    op.operands[0],
                                    op.number("lowBit")?,
                                    op.output()?.width,
                                )]
                            } else {
                                op.operands.iter().map(|&id| Key::Value(id)).collect()
                            }
                        }
                        Key::Slice(source, low, width) => self.parts(source, low, width)?,
                    };
                    path.insert(key, ());
                    let visit = args
                        .iter()
                        .rev()
                        .copied()
                        .map(Action::Need)
                        .collect::<Vec<_>>();
                    pending.push(Action::Build(key, args));
                    pending.extend(visit);
                }
                Action::Build(key, keys) => {
                    path.pop();
                    let args = keys.iter().map(|k| self.here.values[k]).collect::<Vec<_>>();
                    let value = match key {
                        Key::Slice(source, low, width) => {
                            let bits = args.iter().map(|v| v.bit()).collect::<Res<Vec<_>>>()?;
                            let id = if keys == [Key::Value(source)] {
                                self.model.expr(Expr::Slice(width, bits[0], low))
                            } else if bits.len() == 1 {
                                bits[0]
                            } else {
                                self.model.expr(Expr::Concat(width, bits))
                            };
                            Data::Bit(id)
                        }
                        Key::Value(id) => {
                            let (i, op) = self.producer(id)?;
                            let mut data = self.expression(i, op, &args)?;
                            if let Some(&Data::Bit(wire)) = self.here.values.get(&key) {
                                self.model.connect(self.name(wire)?, data.bit()?);
                                data = Data::Bit(wire);
                            } else if !self.hints.is_empty() {
                                let op_key = format!("{}/{i}", self.here.def.name());
                                if let Some(label) = self.hints.get(&op_key) {
                                    if !self.taken.reserved(&self.here.scope.prefix, label) {
                                        let name = self.fresh(label);
                                        data = Data::Bit(self.wire(name, data.bit()?));
                                    }
                                }
                            }
                            data
                        }
                    };
                    self.here.values.insert(key, value);
                }
            }
        }
        self.here.get(id)
    }

    // A mux may hold its previous data. Positive scalar AND/OR feedback
    // can also describe storage. Neither inversion nor a selector is legal
    // on a hold path, even if other edges on the path look like a latch.
    fn feedback(&mut self, path: &IndexMap<Key, ()>, at: usize) -> Res<()> {
        let mut cycle = Vec::new();
        for &key in path.keys().skip(at) {
            if let Key::Value(id) = key {
                cycle.push((id, self.producer(id)?.1));
            }
        }
        let Some(&(id, op)) = cycle.first() else {
            return Err("combinational cycle through slice".into());
        };
        if matches!(path.get_index(at).map(|(k, _)| k), Some(Key::Slice(..))) {
            return Err(self.unsupported(op, "combinational cycle through slice"));
        }
        if op.output()?.depth > 0 {
            return Err(self.unsupported(op, "combinational cycle through aggregate"));
        }
        let scalar = cycle.iter().all(|(_, edge)| edge.results[0].width == 1);
        let (mut mux, mut and, mut or) = (false, false, false);
        let mut input_gate = false;
        for (i, (_, edge)) in cycle.iter().enumerate() {
            let (next_id, next) = cycle[(i + 1) % cycle.len()];
            match edge.name.as_str() {
                "comb.mux" => {
                    if edge.operands[0] == next_id {
                        return Err(self.unsupported(edge, "combinational cycle through selector"));
                    }
                    mux = true;
                }
                // FIRRTL case optimization turns a mux tree into a dynamic
                // read of a literal list of data values. Only the data
                // edge of that exact pair can hold. Never follow an index.
                "hw.array_get" => {
                    if edge.operands[1] == next_id {
                        return Err(self.unsupported(edge, "combinational cycle through selector"));
                    }
                    if edge.operands[0] != next_id
                        || next.name != "hw.array_create"
                        || next.operands.len() < 2
                        || self
                            .producer(edge.operands[1])
                            .is_ok_and(|(_, index)| index.name == "hw.constant")
                    {
                        return Err(self.unsupported(edge, "combinational cycle through array"));
                    }
                    mux = true;
                }
                "hw.array_create"
                    if cycle[(i + cycle.len() - 1) % cycle.len()].1.name == "hw.array_get" => {}
                "comb.and" | "comb.or" if scalar => {
                    and |= edge.name == "comb.and";
                    or |= edge.name == "comb.or";
                    // mux(set, 1, q) and mux(keep, q, 0) can fold into
                    // single gates. Their independent control must be a
                    // module input, never another copy of the held value.
                    input_gate |= edge
                        .operands
                        .iter()
                        .any(|id| !self.here.producers.contains_key(id));
                }
                "comb.concat" | "comb.extract" | "hw.wire" => (),
                _ => return Err(self.unsupported(edge, "combinational cycle")),
            }
        }
        if !(mux || input_gate || (and && or)) {
            return Err(self.unsupported(op, "combinational cycle"));
        }
        if !self.here.values.contains_key(&Key::Value(id)) {
            let name = self.fresh(&format!("hold_{id}"));
            let target = self.net(name, op.output()?.width);
            self.here.bind(id, Data::Bit(target));
        }
        Ok(())
    }

    // Slice only the requested ranges of a concatenation. Following all
    // operands would turn legal disjoint bus routing into false cycles.
    fn parts(&self, source: u32, low: u32, width: u32) -> Res<Vec<Key>> {
        let mut id = source;
        let mut seen = HashSet::new();
        let op = loop {
            let Ok((_, op)) = self.producer(id) else {
                return Ok(vec![Key::Value(source)]);
            };
            if op.name != "hw.wire" {
                break op;
            }
            if !seen.insert(id) {
                return Err(self.unsupported(op, "combinational cycle through wire"));
            }
            id = op.operands[0];
        };
        if op.name != "comb.concat" {
            return Ok(vec![Key::Value(source)]);
        }
        let mut result = Vec::new();
        let mut offset = op.output()?.width;
        for &part in &op.operands {
            let bits = *self.here.widths.get(&part).ok_or("Missing bit width")?;
            offset = offset.checked_sub(bits).ok_or("Invalid concat width")?;
            let left = low.saturating_sub(offset);
            let right = low.saturating_add(width).saturating_sub(offset).min(bits);
            if left >= right {
                continue;
            }
            result.push(if left == 0 && right == bits {
                Key::Value(part)
            } else {
                Key::Slice(part, left, right - left)
            });
        }
        Ok(result)
    }

    pub(super) fn expression(&mut self, i: usize, op: &'a Operation, args: &[Data]) -> Res<Data> {
        let result = op.output()?;
        let width = result.width;
        if result.depth > 0 {
            return self.array_expression(i, op, args);
        }
        match op.name.as_str() {
            "seq.firmem.read_port" => return self.firmem_read(op, args).map(Data::Bit),
            "hw.array_get" => {
                return self
                    .read_word(args[0].array()?, args[1].bit()?)
                    .map(Data::Bit)
            }
            "hw.bitcast" => return self.pack_array(args[0], width).map(Data::Bit),
            _ => (),
        }
        let args = args.iter().map(|d| d.bit()).collect::<Res<Vec<_>>>()?;
        if self.synth {
            if let Some(gate) = self.gate_expr(op, &args)? {
                return Ok(Data::Bit(gate));
            }
        }
        let expr = match op.name.as_str() {
            "hw.constant" | "arith.constant" => {
                self.literal(integer(op.attribute("value")?, width)?, width)
            }
            "hw.wire" => {
                let name = self.storage(i, format!("wire_{}", result.id));
                self.wire(name, args[0])
            }
            "comb.extract" | "seq.to_clock" | "seq.from_clock" => args[0],
            "seq.const_clock" => self.literal(
                match op.attribute("value")? {
                    "#seq<clock_constant low> : !seq.clock" => 0,
                    "#seq<clock_constant high> : !seq.clock" => 1,
                    _ => return Err(self.unsupported(op, "unknown constant clock level")),
                },
                1,
            ),
            "seq.clock_inv" => {
                let inv = self.model.expr(Expr::Unary(1, "~".into(), args[0]));
                let name = self.materialize(inv, &format!("inverted_clock_{}", result.id));
                self.signal(1, name)
            }
            "arith.extui" => self.model.expr(Expr::Resize(width, args[0])),
            "comb.mux" | "arith.select" => self.mux(args[0], args[1], args[2]),
            "comb.concat" => self.model.expr(Expr::Concat(width, args)),
            "comb.replicate" => {
                let count = width
                    .checked_div(self.width(args[0]))
                    .ok_or_else(|| self.unsupported(op, "cannot replicate a zero width value"))?;
                if count > 1 << 24 {
                    return Err(self.unsupported(op, "oversized bit replication"));
                }
                self.model
                    .expr(Expr::Concat(width, vec![args[0]; count as usize]))
            }
            "comb.parity" => self
                .model
                .expr(Expr::Unary(1, "reduce_xor".into(), args[0])),
            "comb.icmp" => {
                let pred = PREDICATES
                    .get(op.number("predicate")? as usize)
                    .ok_or_else(|| self.unsupported(op, "unknown comparison predicate"))?;
                self.model
                    .expr(Expr::Binary(1, (*pred).into(), args[0], args[1]))
            }
            name => {
                let op_name =
                    binary(name).ok_or_else(|| self.unsupported(op, "unsupported operation"))?;
                args.into_iter()
                    .reduce(|a, b| self.model.expr(Expr::Binary(width, op_name.into(), a, b)))
                    .ok_or_else(|| self.unsupported(op, "expected operands"))?
            }
        };
        Ok(Data::Bit(expr))
    }
}
