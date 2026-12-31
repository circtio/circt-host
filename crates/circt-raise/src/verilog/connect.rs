//! Child port connections and continuous assignments. Analyze reads per bit
//! before filling unused gaps. Re-route sub-slices around reassembled buses
//! so independent assignments cannot create artificial combinational loops.
use super::*;
type Parts = HashMap<String, Vec<(usize, usize, Id)>>;

impl Module<'_> {
    pub(super) fn indexed_writes(&self) -> HashSet<Node> {
        let body = self.body;
        let mut indexed = HashSet::new();
        if !body.symbols.iter().any(|&id| {
            let n = &body[id];
            let (a, b) = n.bounds();
            n.kind == "Variable" && n.flag("unpacked") && a.abs_diff(b) < 8
        }) {
            return indexed;
        }
        for &symbol in &body.symbols {
            if body[symbol].kind != "ProceduralBlock" {
                continue;
            }
            let mut induction = HashSet::new();
            for id in body.walk(body[symbol].id("body")) {
                let n = &body[id];
                if n.kind == "ForLoop" {
                    induction.extend(n.ids("variables"));
                    for init in n.ids("initializers") {
                        let lhs = &body[body[init].id("left")];
                        if body[init].kind == "Assignment" && lhs.kind == "NamedValue" {
                            induction.insert(lhs.id("symbol"));
                        }
                    }
                }
                if n.kind != "Assignment" {
                    continue;
                }
                let target = &body[n.id("left")];
                if target.kind != "ElementSelect" {
                    continue;
                }
                let value = &body[target.id("value")];
                let selector = target.id("selector");
                if value.kind != "NamedValue"
                    || !value.flag("unpacked")
                    || !body[selector].fields["constant"].is_null()
                {
                    continue;
                }
                if body.walk(selector).any(|id| {
                    let expr = &body[id];
                    let sym = expr.id("symbol");
                    expr.kind == "NamedValue"
                        && !induction.contains(&sym)
                        && !body[sym].is_parameter()
                }) {
                    indexed.insert(value.id("symbol"));
                }
            }
        }
        indexed
    }

    pub(super) fn bind(&mut self, child: &config::Child, config: &Config) -> Result<()> {
        let body = self.body;
        let sym = &body[child.symbol];
        let ident = identifier(&child.ident.replace('.', "_"))?;
        let mut links = vec![];
        for connection in sym.list("connections") {
            let port = &body[index(&connection[0])];
            let expression = index(&connection[1]);
            let incoming = port.text("direction") == "In";
            let bits = port.bits;
            let pin = port.name();
            if expression == 0 && !incoming {
                continue;
            }
            let wire = if incoming {
                let value = if expression == 0 {
                    let key = format!("{}.{pin}", sym.text("definition"));
                    let level=self.input.bindings.get(&key).ok_or_else(||sym.error(format!("Open input {ident}.{pin} needs an explicit two-state binding for {key}")))?;
                    let n: BigInt = level
                        .to_string()
                        .parse()
                        .map_err(|_| "Invalid binding value")?;
                    if n < BigInt::zero() || n.bits() > bits as u64 {
                        return Err(sym.error(format!("Binding {key} does not fit in {bits} bits")));
                    }
                    self.bindings
                        .insert(format!("{ident}.{pin}"), level.clone());
                    self.graph.literal(n, bits)
                } else {
                    self.expr(expression, None)?
                };
                if self.graph.nodes[value].op == "signal" {
                    self.graph.nodes[value].name().into()
                } else {
                    let wire = self.bridge(format!("{ident}_{pin}"), bits);
                    self.comb
                        .insert(wire.clone(), self.graph.resize(value, bits, port.signed));
                    wire
                }
            } else {
                let expr = &body[expression];
                if expr.kind != "Assignment" {
                    return Err(expr.error("Expected an assignable output port connection"));
                }
                let target = self.whole_target(expr.id("left"));
                let n = &body[target];
                if n.kind == "NamedValue" && n.bits == bits {
                    let wire = self.signal_name(n.id("symbol"))?;
                    self.driver(&wire, expression)?;
                    wire
                } else {
                    let wire = self.bridge(format!("{ident}_{pin}"), bits);
                    self.driver(&wire, expression)?;
                    let signal = self.reference(&wire)?;
                    let value = self.graph.resize(signal, n.bits, port.signed);
                    self.continuous(target, value)?;
                    wire
                }
            };
            links.push((
                if incoming { "in".into() } else { "out".into() },
                pin.into(),
                wire,
            ));
        }
        let mut overrides = if config.reusable() {
            config.values.clone()
        } else {
            Map::new()
        };
        if self.config.reusable() {
            let formal = sym
                .ids("parameters")
                .find(|&id| !body[id].flag("local"))
                .ok_or("Missing forwarded width")?;
            overrides.clear();
            overrides.insert(
                body[formal].name().into(),
                json!(body[self.config.params[0]].name()),
            );
        }
        self.instances
            .push((ident, child.module.clone(), overrides, links));
        Ok(())
    }

    pub(super) fn signal_reads(
        &self,
        mut roots: Vec<Id>,
        mut masks: Masks,
        memories: bool,
    ) -> Result<Masks> {
        let mut seen = HashSet::new();
        while let Some(id) = roots.pop() {
            if !seen.insert(id) {
                continue;
            }
            let node = &self.graph.nodes[id];
            match node.op {
                "signal" => {
                    masks.insert(node.name().into(), BigInt::from(-1));
                }
                "part" if self.graph.nodes[node.arg(0)].op == "signal" => {
                    let name = self.graph.nodes[node.arg(0)].name();
                    *masks.entry(name.into()).or_default() |=
                        mask(node.width.fixed()?) << node.arg(1);
                }
                "part" | "repeat" => roots.push(node.arg(0)),
                "read" => {
                    if memories {
                        masks.insert(node.name().into(), BigInt::from(-1));
                    }
                    roots.push(node.arg(1));
                }
                "literal" | "parameter" => (),
                _ => roots.extend(node.args.iter().map(index)),
            }
        }
        Ok(masks)
    }

    pub(super) fn consumed(&self) -> Result<Masks> {
        let mut masks = Masks::new();
        let mut use_pin = |pin: &str| {
            masks.insert(pin.into(), BigInt::from(-1));
        };
        for (direction, name, _, _) in &self.ports {
            if direction == "out" {
                use_pin(name)
            }
        }
        for (_, _, _, links) in &self.instances {
            for (direction, _, wire) in links {
                if direction == "in" {
                    use_pin(wire)
                }
            }
        }
        let mut roots: Vec<_> = self.comb.values().copied().collect();
        for seq in &self.sequential {
            roots.extend(seq.assignments.values().copied());
            use_pin(&seq.clock);
            if let Some(reset) = &seq.reset {
                use_pin(reset)
            }
        }
        for write in &self.writes {
            for pin in &write[1..] {
                use_pin(pin)
            }
        }
        for group in self.fragments.values() {
            roots.extend(group.iter().map(|entry| entry.2))
        }
        self.signal_reads(roots, masks, false)
    }

    pub(super) fn connect_fragments(&mut self) -> Result<()> {
        let masks = self.consumed()?;
        let mut parts = Parts::new();
        let mut split = HashSet::new();
        for (name, mut entries) in std::mem::take(&mut self.fragments) {
            let mut values = vec![];
            let mut expected = 0;
            let mut last = 0;
            entries.sort_by_key(|entry| entry.0);
            for (offset, width, mut value, target) in entries {
                last = target;
                if offset < expected {
                    return Err(self.body[target]
                        .error(format!("Overlapping assignments to {name} at bit {offset}")));
                }
                if offset > expected {
                    values.push(self.unused_range(&masks, &name, expected, offset, target)?)
                }
                let end = offset.checked_add(width).ok_or("Invalid bit range")?;
                if !matches!(self.graph.nodes[value].op, "signal" | "literal") {
                    let part =
                        self.bridge(format!("{name}_{}_{offset}", end.saturating_sub(1)), width);
                    self.comb.insert(part.clone(), value);
                    value = self.reference(&part)?;
                    split.insert(part);
                }
                parts
                    .entry(name.clone())
                    .or_default()
                    .push((offset, width, value));
                values.push(value);
                expected = end;
            }
            let bits = self.width(&name)?.fixed()?;
            if expected != bits {
                values.push(self.unused_range(&masks, &name, expected, bits, last)?)
            }
            self.driver(&name, last)?;
            values.reverse();
            self.comb.insert(name, self.graph.cat(&values)?);
        }
        if !parts.is_empty() {
            self.route_slices(&parts)?;
            self.route_masked_bits(&split)?;
        }
        self.check_sources(&masks)
    }

    pub(super) fn route_slices(&mut self, parts: &Parts) -> Result<()> {
        for i in 0..self.graph.nodes.len() {
            let n = self.graph.nodes[i].clone();
            if n.op != "part" {
                continue;
            }
            let parent = &self.graph.nodes[n.arg(0)];
            if parent.op != "signal" {
                continue;
            }
            let Some(pieces) = parts.get(parent.name()) else {
                continue;
            };
            let width = n.width.fixed()?;
            let low = n.arg(1);
            let mut items = vec![];
            let mut count = 0;
            for &(start, size, data) in pieces {
                let left = start.max(low);
                let right = (start + size).min(low + width);
                if left < right {
                    items.push(self.graph.part(data, left - start, right - left)?);
                    count += right - left;
                }
            }
            if !items.is_empty() && count == width {
                items.reverse();
                let replacement = self.graph.cat(&items)?;
                self.graph.nodes[i] = self.graph.nodes[replacement].clone();
            }
        }
        Ok(())
    }

    /// Preserve the names of packed signals unless a dependency returns
    /// to the same word. A serial chain assembled from separate lanes can
    /// look cyclic until each selection is routed to its actual source.
    pub(super) fn route_concats(
        &mut self,
        registered: &HashMap<String, HashSet<String>>,
    ) -> Result<()> {
        let mut candidates = IndexSet::new();
        for node in &self.graph.nodes {
            if node.op != "part" {
                continue;
            }
            let parent = &self.graph.nodes[node.arg(0)];
            if parent.op == "signal"
                && self
                    .comb
                    .get(parent.name())
                    .is_some_and(|&value| self.graph.nodes[value].op == "cat")
            {
                candidates.insert(parent.name().to_owned());
            }
        }
        if candidates.is_empty() {
            return Ok(());
        }

        // Treat unregistered child outputs as dependent on every input.
        // Share this list across pins. A large instance can have thousands.
        let mut edges = HashMap::<String, std::rc::Rc<[String]>>::new();
        for (_, child, _, links) in &self.instances {
            let storage = registered
                .get(child)
                .ok_or("Missing child register information")?;
            let inputs: std::rc::Rc<[String]> = links
                .iter()
                .filter(|(d, _, _)| d == "in")
                .map(|(_, _, signal)| signal.clone())
                .collect();
            for (direction, pin, signal) in links {
                if direction == "out" && !storage.contains(pin) {
                    edges.insert(signal.clone(), inputs.clone());
                }
            }
        }
        let mut split = HashSet::new();
        for name in candidates {
            let mut seen = HashSet::new();
            let mut work = vec![name.clone()];
            while let Some(signal) = work.pop() {
                if !seen.insert(signal.clone()) {
                    continue;
                }
                let inputs = match edges.entry(signal) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let Some(&value) = self.comb.get(e.key()) else {
                            continue;
                        };
                        e.insert(
                            self.signal_reads(vec![value], Masks::new(), false)?
                                .into_keys()
                                .collect(),
                        )
                    }
                };
                if inputs.contains(&name) {
                    split.insert(name);
                    break;
                }
                work.extend(inputs.iter().cloned());
            }
        }
        if !split.is_empty() {
            self.controls.projections.clear();
            self.route_masked_bits(&split)?;
        }
        Ok(())
    }

    pub(super) fn route_masked_bits(&mut self, split: &HashSet<String>) -> Result<()> {
        for i in 0..self.graph.nodes.len() {
            let node = self.graph.nodes[i].clone();
            if node.op != "part" {
                continue;
            }
            let parent = &self.graph.nodes[node.arg(0)];
            if parent.op == "signal" && split.contains(parent.name()) {
                let source = self.comb[parent.name()];
                let replacement = self.project(source, node.arg(1), node.width.fixed()?)?;
                self.graph.nodes[i] = self.graph.nodes[replacement].clone();
            }
        }
        Ok(())
    }

    pub(super) fn project(&mut self, value: Id, offset: usize, width: usize) -> Result<Id> {
        let node = self.graph.nodes[value].clone();
        if node.width == Width::Fixed(width) && offset == 0 {
            return Ok(value);
        }
        let key = (value, offset, width);
        if let Some(&result) = self.controls.projections.get(&key) {
            return Ok(result);
        }
        // A series of guarded writes can share both arms of many muxes.
        // Compute each projected slice once while the process graph is stable.
        let result = match node.op {
            "mux" if !self.controls.split.is_empty() => {
                let yes = self.project(node.arg(1), offset, width)?;
                let no = self.project(node.arg(2), offset, width)?;
                Ok(self.graph.mux(node.arg(0), yes, no))
            }
            "&" | "^" | "|" | "~" => {
                let mut inputs = vec![];
                for arg in &node.args {
                    inputs.push(json!(self.project(index(arg), offset, width)?))
                }
                Ok(self.graph.add(node.op, width, inputs))
            }
            "repeat" if self.graph.width(node.arg(0)) == BIT => {
                if width == 1 {
                    Ok(node.arg(0))
                } else {
                    Ok(self
                        .graph
                        .add("repeat", width, vec![node.args[0].clone(), json!(width)]))
                }
            }
            "cat" => {
                let mut items = vec![];
                let mut start = 0;
                for arg in node.args.iter().rev() {
                    let arg = index(arg);
                    let stop = start + self.graph.bits(arg)?;
                    let left = start.max(offset);
                    let right = stop.min(offset + width);
                    if left < right {
                        items.push(self.project(arg, left - start, right - left)?)
                    }
                    start = stop;
                }
                items.reverse();
                self.graph.cat(&items)
            }
            _ => self.graph.part(value, offset, width),
        }?;
        self.controls.projections.insert(key, result);
        Ok(result)
    }

    pub(super) fn check_sources(&mut self, masks: &Masks) -> Result<()> {
        let inputs: HashSet<_> = self
            .ports
            .iter()
            .filter(|p| p.0 == "in")
            .map(|p| p.1.as_str())
            .collect();
        let missing: BTreeSet<_> = masks
            .keys()
            .filter(|name| {
                !self.drivers.contains(*name)
                    && !inputs.contains(name.as_str())
                    && !self.comb.contains_key(*name)
            })
            .collect();
        for name in missing {
            let key = format!("{}.{name}", self.body.definition);
            let value = self
                .input
                .bindings
                .get(&key)
                .ok_or_else(|| self.body.position.error(format!("Undriven signal {key}")))?;
            let width = self.width(name)?;
            let bits = match &width {
                Width::Param(p) => self.config.values[p]
                    .as_u64()
                    .ok_or("Invalid symbolic binding width")?,
                _ => width.fixed()? as u64,
            };
            let n: BigInt = value
                .to_string()
                .parse()
                .map_err(|_| "Invalid signal binding")?;
            if n < BigInt::zero() || n.bits() > bits {
                return Err(self
                    .body
                    .position
                    .error(format!("Binding does not fit {key}")));
            }
            self.bindings.insert(name.clone(), value.clone());
            self.comb.insert(name.clone(), self.graph.literal(n, width));
        }
        Ok(())
    }

    pub(super) fn unused_range(
        &mut self,
        masks: &Masks,
        name: &str,
        start: usize,
        stop: usize,
        target: Node,
    ) -> Result<Id> {
        let width = stop
            .checked_sub(start)
            .ok_or("Invalid net assignment range")?;
        if masks
            .get(name)
            .is_some_and(|bits| !((bits >> start) & mask(width)).is_zero())
        {
            return Err(self.body[target].error(format!(
                "Undriven bits of {name}[{}:{start}] are read",
                stop.saturating_sub(1)
            )));
        }
        self.unused
            .entry(name.into())
            .or_default()
            .push([stop - 1, start]);
        Ok(self.graph.literal(0, width))
    }
}
