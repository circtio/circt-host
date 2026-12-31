//! Assignment sizing, packed offsets, memory forwarding and write masks.
use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Offset {
    Fixed(usize),
    Dynamic(Id),
}
type Pieces = Vec<(String, Offset, Width, Id)>;

impl Module<'_> {
    pub(super) fn whole_target(&self, target: Node) -> Node {
        if self.config.reusable() && self.body.whole_vector(target) {
            self.body[target].id("value")
        } else {
            target
        }
    }

    pub(super) fn rhs(&mut self, target: Node, expr: Node) -> Result<Id> {
        let n = &self.body[self.whole_target(target)];
        let width = if n.kind == "NamedValue" {
            self.config.bits(self.body, n.id("symbol"))
        } else {
            Width::Fixed(n.bits)
        };
        self.assignment_value(expr, width)
    }

    pub(super) fn assignment_value(&mut self, expr: Node, width: Width) -> Result<Id> {
        let value = self.expr(expr, self.config.reusable().then(|| width.clone()))?;
        Ok(self.graph.resize(value, width, self.body[expr].signed))
    }

    // Add enclosing packed offsets without allowing invalid indices to spill
    // into another lane. A dynamic out-of-range shift clears all write bits.
    pub(super) fn packed_target(&mut self, target: Node) -> Result<(String, Id)> {
        let mut offset = self.select(target)?;
        let body = self.body;
        let n = &body[target];
        let mut base = n.id("value");
        while matches!(body[base].kind(), "ElementSelect" | "RangeSelect") {
            let source = &body[body[base].id("value")];
            if source.flag("unpacked") {
                return Err(n.error("Partial writes to unpacked array elements are unsupported"));
            }
            let outer = self.select(base)?;
            let total = source.bits;
            let bits = self
                .graph
                .bits(offset)?
                .max(self.graph.bits(outer)?)
                .max(bit_length(total));
            offset = self.graph.resize(offset, bits, false);
            let outer = self.graph.resize(outer, bits, false);
            let bound = self
                .graph
                .literal(BigInt::from(body[base].bits) - n.bits, bits);
            let fits = self.graph.binary("ule", 1, offset, bound);
            let end = self
                .graph
                .literal(BigInt::from(total) - body[base].bits, bits);
            let valid = self.graph.binary("ule", 1, outer, end);
            let guard = self.graph.binary("&", 1, fits, valid);
            let sum = self.graph.binary("+", bits, outer, offset);
            let outside = self.graph.literal(total, bits);
            offset = self.graph.mux(guard, sum, outside);
            base = body[base].id("value");
        }
        if body[base].kind != "NamedValue" {
            return Err(n.error("Expected a named packed assignment target"));
        }
        Ok((self.signal_name(body[base].id("symbol"))?, offset))
    }

    fn pieces(
        &mut self,
        target: Node,
        value: Id,
        blocking: bool,
        pieces: &mut Pieces,
    ) -> Result<()> {
        let target = self.whole_target(target);
        let body = self.body;
        let n = &body[target];
        match n.kind() {
            "Concatenation" => {
                let mut low = 0;
                for entry in n.list("operands").iter().rev() {
                    let item = index(entry);
                    let width = body[item].bits;
                    let part = self.graph.part(value, low, width)?;
                    self.pieces(item, part, blocking, pieces)?;
                    low += width;
                }
            }
            "NamedValue" => {
                let name = self.signal_name(n.id("symbol"))?;
                let width = self.width(&name)?;
                pieces.push((name, Offset::Fixed(0), width, value));
            }
            "ElementSelect" | "RangeSelect" => {
                let base = &body[n.id("value")];
                if base.flag("unpacked") {
                    if base.kind != "NamedValue" {
                        return Err(n.error("Nested unpacked array assignment"));
                    }
                    let name = self.signal_name(base.id("symbol"))?;
                    let idx = self.expr(n.id("selector"), None)?;
                    if self.memories.contains_key(&name) {
                        return self.memory_write(n, &name, idx, value, blocking);
                    }
                    let offset = self
                        .graph
                        .number(idx)
                        .and_then(|v| v.to_usize())
                        .ok_or_else(|| n.error("Variable write to a split array"))?;
                    let item = self
                        .arrays
                        .get(&name)
                        .and_then(|a| a.get(offset))
                        .ok_or_else(|| n.error("Invalid split array index"))?;
                    pieces.push((item.clone(), Offset::Fixed(0), self.width(item)?, value));
                } else {
                    let (name, idx) = self.packed_target(target)?;
                    let low = if let Some(value) = self.graph.number(idx) {
                        Offset::Fixed(
                            value
                                .to_usize()
                                .ok_or_else(|| n.error("Invalid bit offset"))?,
                        )
                    } else {
                        Offset::Dynamic(idx)
                    };
                    pieces.push((name, low, Width::Fixed(n.bits), value));
                }
            }
            other => return Err(n.error(format!("Unsupported assignment target {other}"))),
        }
        Ok(())
    }

    pub(super) fn memory_write(
        &mut self,
        target: &Fact,
        name: &str,
        idx: Id,
        value: Id,
        blocking: bool,
    ) -> Result<()> {
        let (depth, bits) = self.memories[name];
        if self.controls.initializing {
            let offset = self
                .graph
                .number(idx)
                .and_then(|n| n.to_usize())
                .filter(|&n| n < depth);
            let word = self.graph.number(value);
            let Some((offset, word)) = offset.zip(word) else {
                return Err(target.error("Expected constant memory initialization"));
            };
            self.memory_initial
                .entry(name.into())
                .or_insert_with(|| vec![json!(0); depth])[offset] = integer(&word);
            return Ok(());
        }
        let clock = self
            .controls
            .clock
            .clone()
            .ok_or_else(|| target.error("Memory updates require a clock"))?;
        let data = self.graph.resize(value, bits, false);
        let mut wires: [String; 3] = Default::default();
        for (wire, (port, v)) in
            wires
                .iter_mut()
                .zip([("en", self.controls.guard), ("addr", idx), ("data", data)])
        {
            *wire = if self.graph.nodes[v].op == "signal" {
                self.graph.nodes[v].name().into()
            } else {
                let signal = self.bridge(format!("{name}_write_{port}"), self.graph.width(v));
                self.comb.insert(signal.clone(), v);
                signal
            };
        }
        self.writes.push([
            name.into(),
            clock,
            wires[0].clone(),
            wires[1].clone(),
            wires[2].clone(),
        ]);
        if blocking {
            self.controls
                .forwarding
                .entry(name.into())
                .or_default()
                .push(wires)
        }
        Ok(())
    }

    pub(super) fn array_read(&mut self, id: Node) -> Result<Id> {
        let expr = &self.body[id];
        let name = self.signal_name(self.body[expr.id("value")].id("symbol"))?;
        let idx = self.expr(expr.id("selector"), None)?;
        if let Some(&(depth, bits)) = self.memories.get(&name) {
            let mut value = self.graph.add("read", bits, vec![json!(name), json!(idx)]);
            // Blocking writes are immediately readable within the process.
            // Memory ports still commit once per edge in declaration order.
            for [en, addr, data] in self
                .controls
                .forwarding
                .get(&name)
                .cloned()
                .unwrap_or_default()
            {
                let address = self.reference(&addr)?;
                let span = self.graph.bits(idx)?.max(self.graph.bits(address)?);
                let read = self.graph.resize(idx, span, false);
                let written = self.graph.resize(address, span, false);
                let mut equal = self.graph.binary("==", 1, read, written);
                if bit_length(depth) <= span {
                    let high = self.graph.literal(depth - 1, span);
                    let valid = self.graph.binary("ule", 1, written, high);
                    equal = self.graph.binary("&", 1, equal, valid);
                }
                let enabled = self.reference(&en)?;
                let hit = self.graph.binary("&", 1, enabled, equal);
                let word = self.reference(&data)?;
                value = self.graph.mux(hit, word, value);
            }
            return Ok(value);
        }
        let items = self.arrays.get(&name).ok_or("Missing split array")?.clone();
        if let Some(selector) = self.graph.number(idx) {
            let item = selector
                .to_usize()
                .and_then(|i| items.get(i))
                .ok_or_else(|| expr.error("Invalid split array index"))?;
            return self.reference(item);
        }
        let mut value = self.reference(&items[0])?;
        for (i, item) in items.iter().enumerate().skip(1) {
            let offset = self.graph.literal(i, self.graph.width(idx));
            let test = self.graph.binary("==", 1, idx, offset);
            let signal = self.reference(item)?;
            value = self.graph.mux(test, signal, value);
        }
        Ok(value)
    }

    fn insert(
        &mut self,
        prior: Id,
        low: Offset,
        width: usize,
        value: Id,
        split: bool,
    ) -> Result<Id> {
        let bits = self.graph.bits(prior)?;
        match low {
            Offset::Dynamic(idx) => {
                let ones = self.graph.literal(mask(width), bits);
                let overwrite = self.graph.binary("<<", bits, ones, idx);
                let keep = self.graph.negate(overwrite);
                let kept = self.graph.binary("&", bits, prior, keep);
                let part = self.graph.resize(value, bits, false);
                let new = self.graph.binary("<<", bits, part, idx);
                Ok(self.graph.binary("|", bits, kept, new))
            }
            Offset::Fixed(low) => {
                let mut parts = vec![];
                let end = low
                    .checked_add(width)
                    .filter(|&v| v <= bits)
                    .ok_or("Invalid bit range for packed assignment")?;
                // Only expand a partially driven word on the second pass.
                // Keeping the original graph for state and whole-word defaults
                // avoids duplicating earlier writes for every lane.
                let mut select = |offset, size| {
                    if split {
                        self.project(prior, offset, size)
                    } else {
                        self.graph.part(prior, offset, size)
                    }
                };
                if end < bits {
                    parts.push(select(end, bits - end)?)
                }
                parts.push(value);
                if low > 0 {
                    parts.push(select(0, low)?)
                }
                self.graph.cat(&parts)
            }
        }
    }

    pub(super) fn assign(&mut self, id: Node) -> Result<()> {
        let expr = &self.body[id];
        let (target, value, blocking) = match expr.kind() {
            "UnaryOp"
                if matches!(
                    expr.text("op"),
                    "Preincrement" | "Postincrement" | "Predecrement" | "Postdecrement"
                ) =>
            {
                let target = expr.id("operand");
                let previous = self.expr(target, None)?;
                let width = self.graph.width(previous);
                let op = if expr.text("op").contains("increment") {
                    "+"
                } else {
                    "-"
                };
                let one = self.graph.literal(1, width.clone());
                (target, self.graph.binary(op, width, previous, one), true)
            }
            "Assignment" => {
                if expr.id("timing") != 0 || expr.flag("compound") {
                    return Err(expr.error("Delayed or compound assignment"));
                }
                let target = expr.id("left");
                (
                    target,
                    self.rhs(target, expr.id("right"))?,
                    !expr.flag("nonblocking"),
                )
            }
            _ => return Err(expr.error("Expected an assignment")),
        };
        let mut pieces = vec![];
        self.pieces(target, value, blocking, &mut pieces)?;
        for (name, low, width, mut fragment) in pieces {
            let bits = self.width(&name)?;
            if low == Offset::Fixed(0) && width == bits {
                self.controls.written.insert(name.clone(), BigInt::from(-1));
                self.controls
                    .updates
                    .assigned
                    .insert(name.clone(), BigInt::from(-1));
            } else {
                self.controls.partial.insert(name.clone());
                let width = width.fixed()?;
                if let Offset::Fixed(start) = low {
                    if start >= bits.fixed()? {
                        return Err(expr.error("Packed assignment index out of range"));
                    }
                    let written = mask(width) << start;
                    *self.controls.written.entry(name.clone()).or_default() |= &written;
                    *self
                        .controls
                        .updates
                        .assigned
                        .entry(name.clone())
                        .or_default() |= written;
                } else {
                    self.controls.written.insert(name.clone(), BigInt::from(-1));
                }
                let split = self.controls.split.contains(&name);
                let updates = &self.controls.updates;
                let existing = if blocking {
                    &updates.reads
                } else {
                    &updates.pending
                };
                let old = if let Some(&id) = existing.get(&name) {
                    id
                } else if split
                    || (self.controls.clock.is_some() && !self.controls.locals.contains(&name))
                {
                    self.reference(&name)?
                } else {
                    self.graph.literal(0, bits)
                };
                fragment = self.insert(old, low, width, fragment, split)?;
            }
            let updates = &mut self.controls.updates;
            if blocking {
                updates.reads.insert(name, fragment);
            } else {
                updates.pending.insert(name, fragment);
            }
        }
        Ok(())
    }

    pub(super) fn continuous(&mut self, target: Node, value: Id) -> Result<()> {
        let mut pieces = vec![];
        self.pieces(target, value, false, &mut pieces)?;
        for (name, low, width, fragment) in pieces {
            if low == Offset::Fixed(0) && width == self.width(&name)? {
                self.driver(&name, target)?;
                self.comb.insert(name.clone(), fragment);
            } else {
                let Offset::Fixed(offset) = low else {
                    return Err(self.body[target].error("Variable continuous assignment target"));
                };
                self.fragments.entry(name.clone()).or_default().push((
                    offset,
                    width.fixed()?,
                    fragment,
                    target,
                ));
            }
            self.positions
                .insert(name, self.body[target].position.value());
        }
        Ok(())
    }
}
