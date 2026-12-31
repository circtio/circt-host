//! Procedural lowering with distinct immediate reads and nonblocking updates.
//! Merging both arms retains source priority and latch/hold semantics.
use super::*;
use crate::source::Process as MooreProcess;

#[derive(Clone, Copy)]
enum Branch {
    Statement(Node),
    Case(Node, Id, usize),
}

impl Module<'_> {
    pub(super) fn begin(&mut self) {
        self.controls = Process {
            guard: self.graph.literal(1, 1),
            ..Default::default()
        };
    }

    fn branch(&mut self, branch: Branch) -> Result<()> {
        match branch {
            Branch::Statement(id) => self.statement(id),
            Branch::Case(stmt, selector, at) => self.case(stmt, selector, at),
        }
    }

    fn fork(&mut self, test: Id, yes: Branch, no: Branch) -> Result<()> {
        if let Some(flag) = self.graph.number(test) {
            return self.branch(if flag.is_zero() { no } else { yes });
        }
        let old = self.controls.updates.clone();
        let guard = self.controls.guard;
        self.controls.guard = self.graph.binary("&", 1, guard, test);
        self.branch(yes)?;
        let taken = std::mem::replace(&mut self.controls.updates, old.clone());
        let inv = self.graph.negate(test);
        self.controls.guard = self.graph.binary("&", 1, guard, inv);
        self.branch(no)?;
        let other = std::mem::replace(&mut self.controls.updates, old);
        self.controls.guard = guard;
        for (a, b, blocking) in [
            (&taken.reads, &other.reads, true),
            (&taken.pending, &other.pending, false),
        ] {
            let names: IndexSet<_> = a.keys().chain(b.keys()).collect();
            for name in names {
                let value = if a.get(name) == b.get(name) {
                    a[name]
                } else {
                    let default = self.reference(name)?;
                    self.graph.mux(
                        test,
                        *a.get(name).unwrap_or(&default),
                        *b.get(name).unwrap_or(&default),
                    )
                };
                let update = &mut self.controls.updates;
                if blocking {
                    update.reads.insert(name.clone(), value);
                } else {
                    update.pending.insert(name.clone(), value);
                }
            }
        }
        for (name, bits) in taken.assigned {
            let shared = other
                .assigned
                .get(&name)
                .map_or_else(BigInt::zero, |mask| bits & mask);
            self.controls.updates.assigned.insert(name, shared);
        }
        Ok(())
    }

    pub(super) fn case_match(&mut self, selector: Id, id: Node, mode: &str) -> Result<Id> {
        let expr = &self.body[id];
        let pattern = expr.text("pattern");
        if mode == "Normal" || pattern.is_empty() {
            let value = self.expr(id, None)?;
            return Ok(self.graph.binary("==", 1, selector, value));
        }
        // Wildcards are only meaningful on literal case labels. They never
        // weaken two-state checks on selectors, data or arithmetic.
        for part in self.body.walk(id) {
            let n = &self.body[part];
            match n.kind() {
                "NamedValue" => self.body.check_known(part, &mut self.checked)?,
                "Conversion" if n.flag("implicit") => (),
                "IntegerLiteral" | "UnbasedUnsizedIntegerLiteral" | "Concatenation" => (),
                _ => return Err(n.error("Expected a literal wildcard pattern")),
            }
        }
        let bits = expr.bits;
        if self.config.reusable()
            || self.graph.width(selector) != Width::Fixed(bits)
            || pattern.len() != bits
            || !pattern
                .bytes()
                .all(|x| matches!(x, b'0' | b'1' | b'x' | b'z'))
            || (mode == "WildcardJustZ" && pattern.contains('x'))
        {
            return Err(expr.error("Expected a fixed-width wildcard pattern without casez X bits"));
        }
        let mut mask = BigInt::zero();
        let mut data = BigInt::zero();
        for (i, x) in pattern.bytes().enumerate() {
            if matches!(x, b'0' | b'1') {
                mask.set_bit(i as u64, true)
            }
            if x == b'1' {
                data.set_bit(i as u64, true)
            }
        }
        if mask.is_zero() {
            return Ok(self.graph.literal(1, 1));
        }
        let mask = self.graph.literal(mask, bits);
        let masked = self.graph.binary("&", bits, selector, mask);
        let data = self.graph.literal(data, bits);
        Ok(self.graph.binary("==", 1, masked, data))
    }

    pub(super) fn case(&mut self, id: Node, selector: Id, at: usize) -> Result<()> {
        let stmt = &self.body[id];
        let mode = stmt.text("mode");
        if !matches!(mode, "Normal" | "WildcardXOrZ" | "WildcardJustZ") {
            return Err(stmt.error(format!("Unsupported case condition {mode}")));
        }
        let items = stmt.list("items");
        let Some(item) = items.get(at) else {
            return self.statement(stmt.id("default"));
        };
        if mode == "Normal" && at + 1 == items.len() && stmt.id("default") == 0 {
            let mut values = HashSet::new();
            for group in items {
                for label in group[0].as_array().ok_or("Invalid case labels")? {
                    let value = self.expr(index(label), None)?;
                    values.insert(self.graph.number(value));
                }
            }
            let bits = self.body[stmt.id("expr")].bits;
            if !values.contains(&None)
                && bits < usize::BITS as usize
                && values.len() == 1usize << bits
            {
                return self.statement(index(&item[1]));
            }
        }
        let mut matches = self.graph.literal(0, 1);
        for label in item[0].as_array().ok_or("Invalid case labels")? {
            let part = self.case_match(selector, index(label), mode)?;
            matches = self.graph.binary("|", 1, matches, part);
        }
        self.fork(
            matches,
            Branch::Statement(index(&item[1])),
            Branch::Case(id, selector, at + 1),
        )
    }

    pub(super) fn declare_local(&mut self, symbol: Node) -> Result<()> {
        let name = self.signal_name(symbol)?;
        self.controls.locals.insert(name.clone());
        let width = self.config.bits(self.body, symbol);
        self.widths.insert(name.clone(), width.clone());
        let init = self.body[symbol].id("initializer");
        if init != 0 {
            let value = self.assignment_value(init, width)?;
            self.controls.updates.reads.insert(name, value);
        }
        Ok(())
    }

    pub(super) fn statement(&mut self, id: Node) -> Result<()> {
        if id == 0 {
            return Ok(());
        }
        let body = self.body;
        let stmt = &body[id];
        match stmt.kind() {
            "Empty" => (),
            "List" => {
                for child in stmt.ids("list") {
                    self.statement(child)?
                }
            }
            "Block" => self.statement(stmt.id("body"))?,
            "ExpressionStatement" => self.assign(stmt.id("expr"))?,
            "Conditional" => {
                let condition = self.condition(stmt)?;
                self.fork(
                    condition,
                    Branch::Statement(stmt.id("yes")),
                    Branch::Statement(stmt.id("no")),
                )?;
            }
            "VariableDeclaration" => {
                let sym = &body[stmt.id("symbol")];
                if !self.controls.initializing
                    && sym.id("initializer") != 0
                    && sym.text("lifetime") == "Static"
                {
                    return Err(sym.error(format!(
                        "Static block initializer on {}. Move the declaration to module scope",
                        sym.name()
                    )));
                }
                self.declare_local(stmt.id("symbol"))?;
            }
            "Case" => {
                let selector = self.expr(stmt.id("expr"), None)?;
                self.case(id, selector, 0)?;
            }
            "ForLoop" => {
                for var in stmt.ids("variables") {
                    self.declare_local(var)?
                }
                for init in stmt.ids("initializers") {
                    self.assign(init)?;
                    let lhs = &body[body[init].id("left")];
                    if body[init].kind == "Assignment" && lhs.kind == "NamedValue" {
                        let name = self.signal_name(lhs.id("symbol"))?;
                        self.controls.induction.insert(name);
                    }
                }
                for _ in 0..65536 {
                    let test = self.expr(stmt.id("stop"), None)?;
                    let step = self.graph.number(test).ok_or_else(|| {
                        stmt.error("Loop bounds must be constant during elaboration")
                    })?;
                    if step.is_zero() {
                        return Ok(());
                    }
                    self.statement(stmt.id("body"))?;
                    for update in stmt.ids("steps") {
                        self.assign(update)?
                    }
                }
                return Err(stmt.error("Loop did not terminate in 65536 iterations"));
            }
            other => return Err(stmt.error(format!("Unsupported statement {other}"))),
        }
        Ok(())
    }

    pub(super) fn function(&mut self, expr: &Fact) -> Result<Id> {
        let id = expr.id("subroutine");
        if self.call_stack.contains(&id) {
            return Err(expr.error("Recursive function call"));
        }
        let mut args = vec![];
        for argument in expr.ids("arguments") {
            args.push(self.expr(argument, None)?)
        }
        self.call_stack.insert(id);
        let old = std::mem::take(&mut self.controls.updates);
        self.controls.updates.reads = old.reads.clone();
        let locals = std::mem::take(&mut self.controls.locals);
        let clock = self.controls.clock.take();
        let function = &self.body[id];
        let result = self.signal_name(function.id("result"))?;
        let width = function.id("return_width");
        self.widths.insert(result.clone(), Width::Fixed(width));
        self.controls.locals.insert(result.clone());
        self.controls
            .updates
            .reads
            .insert(result.clone(), self.graph.literal(0, width));
        for (param, value) in function.ids("arguments").zip(args) {
            let formal = &self.body[param];
            if formal.text("direction") != "In" {
                return Err(formal.error("Function with an output or reference argument"));
            }
            self.declare_local(param)?;
            let name = self.signal_name(param)?;
            self.controls.updates.reads.insert(name, value);
        }
        self.statement(function.id("body"))?;
        if !self.controls.updates.pending.is_empty() || !self.complete(&result) {
            return Err(expr.error("Function must assign every result bit on every path"));
        }
        let value = self.controls.updates.reads[&result];
        self.controls.updates = old;
        self.controls.locals = locals;
        self.controls.clock = clock;
        self.call_stack.remove(&id);
        Ok(value)
    }

    pub(super) fn complete(&self, name: &str) -> bool {
        self.controls
            .updates
            .assigned
            .get(name)
            .is_some_and(|bits| {
                bits == &BigInt::from(-1)
                    || matches!(self.widths.get(name),Some(Width::Fixed(n)) if bits==&mask(*n))
            })
    }

    pub(super) fn reset_value(&self, id: Id) -> Option<Value> {
        let n = &self.graph.nodes[id];
        if n.op == "literal" {
            return n.args.last().cloned();
        }
        if n.op != "repeat" {
            return None;
        }
        let part = n.arg(0);
        let unit = self.graph.number(part)?;
        if n.args[1].is_number() {
            let denominator = mask(self.graph.bits(part).ok()?);
            if denominator.is_zero() {
                return None;
            }
            Some(integer(
                &(unit * (mask(n.width.fixed().ok()?) / denominator)),
            ))
        } else if self.graph.width(part) == BIT {
            Some(integer(&(-unit)))
        } else {
            None
        }
    }

    pub(super) fn reset_test(&mut self, id: Id, reset: &str, low: bool) -> Result<bool> {
        let node = self.graph.nodes[id].clone();
        match node.op {
            "~" => return self.reset_test(node.arg(0), reset, !low),
            "resize" | "signed_resize" => return self.reset_test(node.arg(0), reset, low),
            "==" | "!=" => {
                for (input, c) in [(0, 1), (1, 0)] {
                    if let Some(level) = self
                        .graph
                        .number(node.arg(c))
                        .filter(|x| x.is_zero() || x.is_one())
                    {
                        return self.reset_test(
                            node.arg(input),
                            reset,
                            low ^ (node.op == "!=") ^ level.is_zero(),
                        );
                    }
                }
            }
            _ => (),
        }
        Ok(!low && id == self.reference(reset)?)
    }

    pub(super) fn reset_first(&mut self, stmt: Node, event: Node) -> Result<bool> {
        let body = self.body;
        let statement = &body[stmt];
        let test = if statement.kind == "Conditional" {
            self.condition(statement)?
        } else if statement.kind == "ExpressionStatement"
            && body[statement.id("expr")].kind == "Assignment"
        {
            let mut rhs = &body[body[statement.id("expr")].id("right")];
            while rhs.kind == "Conversion" && rhs.flag("implicit") {
                rhs = &body[rhs.id("operand")]
            }
            if rhs.kind != "ConditionalOp" {
                return Ok(false);
            }
            self.condition(rhs)?
        } else {
            return Ok(false);
        };
        let name = self.signal_name(body[body[event].id("expr")].id("symbol"))?;
        self.reset_test(test, &name, body[event].text("edge") == "NegEdge")
    }

    pub(super) fn sensitivity(&mut self, events: &[Node]) -> Result<Masks> {
        let mut pins = Masks::new();
        for &event in events {
            let id = self.body[event].id("expr");
            let expr = &self.body[id];
            if self.body[event].id("iff") != 0 {
                return Err(expr.error("Conditional event in a sensitivity list"));
            }
            if expr.kind == "NamedValue" {
                pins.insert(self.signal_name(expr.id("symbol"))?, BigInt::from(-1));
                continue;
            }
            if matches!(expr.kind(), "ElementSelect" | "RangeSelect")
                && !self.body[expr.id("value")].flag("unpacked")
                && !self.config.reusable()
            {
                let (name, offset) = self.packed_target(id)?;
                if let Some(start) = self.graph.number(offset).and_then(|x| x.to_usize()) {
                    if start
                        .checked_add(expr.bits)
                        .is_some_and(|end| self.widths[&name].fixed().is_ok_and(|bits| end <= bits))
                    {
                        *pins.entry(name).or_default() |= mask(expr.bits) << start;
                        continue;
                    }
                }
            }
            return Err(expr.error("Expected a signal or fixed slice in the sensitivity list"));
        }
        Ok(pins)
    }

    pub(super) fn check_sensitivity(
        &self,
        sym: &Fact,
        pins: &Masks,
        updates: &Assigns,
    ) -> Result<()> {
        let reads = self.signal_reads(updates.values().copied().collect(), Masks::new(), true)?;
        for (name, mut bits) in reads {
            if bits < BigInt::zero() {
                if let Some(Width::Fixed(n)) = self.widths.get(&name) {
                    bits = mask(*n)
                }
            }
            if !(bits & !pins.get(&name).cloned().unwrap_or_default()).is_zero() {
                return Err(sym.error(format!("Incomplete sensitivity list for {name}")));
            }
        }
        Ok(())
    }

    pub(super) fn match_process<'b>(
        &self,
        sym: &Fact,
        procs: &mut Vec<&'b MooreProcess>,
    ) -> Result<&'b MooreProcess> {
        let pos = &sym.position;
        let i = procs
            .iter()
            .position(|p| {
                p.origins.iter().any(|o| {
                    o.line == pos.1
                        && (o.column == 0 || o.column == pos.2)
                        && relative(&o.file, &self.input.root) == pos.0
                })
            })
            .ok_or_else(|| sym.error("Missing typed Moore process at this location"))?;
        Ok(procs.remove(i))
    }

    pub(super) fn updates(&self, sym: &Fact, during_reset: bool) -> Result<Assigns> {
        let state = &self.controls.updates;
        if state.pending.keys().any(|k| state.reads.contains_key(k)) {
            let where_ = if during_reset {
                "during asynchronous reset"
            } else {
                "to a signal"
            };
            return Err(sym.error(format!(
                "Mixed blocking and non-blocking assignments {where_}"
            )));
        }
        let mut updates = state.reads.clone();
        updates.extend(state.pending.clone());
        Ok(updates)
    }

    pub(super) fn asynchronous(
        &mut self,
        sym: &Fact,
        mut stmt: Node,
        reset: &str,
        low: bool,
        expected: Id,
    ) -> Result<(Node, Map<String, Value>)> {
        let mut values = Map::new();
        let statement = &self.body[stmt];
        if statement.kind == "Conditional" && {
            let guard = self.condition(statement)?;
            self.reset_test(guard, reset, low)?
        } {
            self.statement(statement.id("yes"))?;
            for (name, value) in self.updates(sym, true)? {
                let n = self
                    .reset_value(value)
                    .ok_or_else(|| sym.error("Asynchronous reset values must be constant"))?;
                values.insert(name, n);
            }
            self.controls.updates = Updates::default();
            self.controls.guard = self.graph.negate(expected);
            stmt = statement.id("no");
        } else if statement.kind == "ExpressionStatement"
            && self.body[statement.id("expr")].kind == "Assignment"
        {
            self.assign(statement.id("expr"))?;
            for (name, value) in self.controls.updates.pending.clone() {
                let node = self.graph.nodes[value].clone();
                let error = || sym.error("Expected a ternary asynchronous reset assignment");
                if node.op != "mux" || !self.reset_test(node.arg(0), reset, low)? {
                    return Err(error());
                }
                values.insert(
                    name.clone(),
                    self.reset_value(node.arg(1)).ok_or_else(error)?,
                );
                self.controls.updates.pending.insert(name, node.arg(2));
            }
            stmt = 0;
        } else {
            return Err(sym.error("Asynchronous reset condition must match the sensitivity list"));
        }
        Ok((stmt, values))
    }

    pub(super) fn process(&mut self, id: Node, procs: &mut Vec<&MooreProcess>) -> Result<()> {
        self.begin();
        let body = self.body;
        let sym = &body[id];
        let mut stmt = sym.id("body");
        if sym.text("procedure") == "Initial" {
            while body[stmt].kind == "Block" {
                stmt = body[stmt].id("body")
            }
            if body[stmt].kind == "Empty"
                || body[stmt].kind == "List" && body[stmt].list("list").is_empty()
            {
                return Ok(());
            }
            self.match_process(sym, procs)?;
            self.controls.initializing = true;
            self.statement(stmt)?;
            if !self.controls.updates.pending.is_empty() {
                return Err(sym.error("A static initializer cannot schedule a non-blocking update"));
            }
            for (name, &expr) in &self.controls.updates.reads {
                if self.controls.locals.contains(name) {
                    continue;
                }
                let value = self
                    .reset_value(expr)
                    .ok_or_else(|| sym.error("Initial register value must be constant"))?;
                self.initial.insert(name.clone(), value);
            }
            self.begin();
            return Ok(());
        }
        let process = self.match_process(sym, procs)?;
        let mut events = vec![];
        if body[stmt].kind == "Timed" {
            let timing = body[stmt].id("timing");
            match body[timing].kind() {
                "EventList" => events.extend(body[timing].ids("events")),
                "SignalEvent" => events.push(timing),
                "ImplicitEvent" => (),
                _ => return Err(sym.error("Unsupported event control")),
            }
            stmt = body[stmt].id("stmt");
        }
        let explicit_hold = process.kind == "always_latch";
        if events.is_empty() && !explicit_hold && process.kind != "always_comb" {
            return Err(sym.error("Expected always_comb, always_latch or a clocked process"));
        }
        let mut edges: Vec<_> = process.events.iter().map(|e| e.edge.as_str()).collect();
        if edges.len() != events.len()
            || edges.iter().zip(&events).any(|(&edge, &id)| {
                let source = body[id].text("edge");
                if source == "None_" {
                    edge != "any_change"
                } else {
                    !source.eq_ignore_ascii_case(edge)
                }
            })
        {
            return Err(sym.error("Slang and Moore disagree on clock edges"));
        }
        let sensitivity = if !events.is_empty() && edges.iter().all(|&edge| edge == "any_change") {
            let pins = self.sensitivity(&events)?;
            events.clear();
            Some(pins)
        } else {
            None
        };
        if events
            .iter()
            .any(|&e| body[e].id("iff") != 0 || body[body[e].id("expr")].kind != "NamedValue")
        {
            return Err(sym.error("Clock or reset must be a signal"));
        }
        if !events.is_empty() {
            if events.len() > 2 || edges.iter().any(|&e| !matches!(e, "posedge" | "negedge")) {
                return Err(sym.error("Expected a clock edge and optional asynchronous reset"));
            }
            if events.len() == 2 {
                while body[stmt].kind == "Block" {
                    stmt = body[stmt].id("body")
                }
                if self.reset_first(stmt, events[0])? {
                    events.reverse();
                    edges.reverse()
                }
            }
            let mut clock = self.signal_name(body[body[events[0]].id("expr")].id("symbol"))?;
            if edges[0] == "negedge" {
                if !self.inverted.contains_key(&clock) {
                    let inverted = self.bridge(format!("{clock}_n"), 1);
                    let input = self.reference(&clock)?;
                    self.comb.insert(inverted.clone(), self.graph.negate(input));
                    self.inverted.insert(clock.clone(), inverted);
                }
                clock = self.inverted[&clock].clone();
            }
            self.controls.clock = Some(clock);
        }
        let mut reset = None;
        let mut reset_active_low = None;
        let mut reset_values = None;
        let mut expected = None;
        if events.len() == 2 {
            let name = self.signal_name(body[body[events[1]].id("expr")].id("symbol"))?;
            let low = edges[1] == "negedge";
            let signal = self.reference(&name)?;
            let test = if low {
                self.graph.negate(signal)
            } else {
                signal
            };
            let (remaining, values) = self.asynchronous(sym, stmt, &name, low, test)?;
            stmt = remaining;
            reset = Some(name);
            reset_active_low = Some(low);
            reset_values = Some(values);
            expected = Some(test);
        }
        self.statement(stmt)?;
        let mut updates = self.updates(sym, false)?;
        if let Some(values) = &reset_values {
            for key in values.keys() {
                updates.entry(key.clone()).or_insert(self.reference(key)?);
            }
        }
        for name in &self.controls.induction {
            updates.shift_remove(name);
        }
        for name in self.controls.locals.clone() {
            if self.controls.induction.contains(&name) {
                continue;
            }
            if self.controls.clock.is_some()
                && updates
                    .get(&name)
                    .is_some_and(|id| self.graph.number(*id).is_none())
                && !self.complete(&name)
            {
                self.wire(&name, self.width(&name)?);
            } else {
                updates.shift_remove(&name);
            }
        }
        for name in updates.keys() {
            self.driver(name, id)?;
            self.positions.insert(name.clone(), sym.position.value());
        }
        if let Some(clock) = self.controls.clock.take() {
            if !updates.is_empty() {
                if let (Some(values), Some(expected)) = (&reset_values, expected) {
                    for (name, id) in &mut updates {
                        if !values.contains_key(name) {
                            let previous = self.reference(name)?;
                            *id = self.graph.mux(expected, previous, *id);
                        }
                    }
                }
                self.sequential.push(Sequential {
                    clock,
                    reset,
                    reset_active_low,
                    reset_values,
                    assignments: updates,
                    initial_values: Map::new(),
                });
            }
        } else {
            for name in updates
                .keys()
                .filter(|name| !self.complete(name))
                .cloned()
                .collect::<Vec<_>>()
            {
                if !explicit_hold {
                    return Err(sym.error(format!("Inferred latch on {name}")));
                }
                if self.controls.partial.contains(&name) {
                    return Err(sym.error(format!("Partial write to transparent latch {name}")));
                }
                if self.initial.contains_key(&name) {
                    return Err(sym.error(format!("Initial value on transparent latch {name}")));
                }
                self.latches.insert(name);
            }
            if let Some(pins) = sensitivity {
                self.check_sensitivity(sym, &pins, &updates)?
            }
            self.comb.extend(updates);
        }
        self.begin();
        Ok(())
    }
}
