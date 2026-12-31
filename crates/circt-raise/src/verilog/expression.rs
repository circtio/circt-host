//! SystemVerilog assignment sizing and two-state expression lowering.
use super::*;

fn comparison(op: &str) -> bool {
    matches!(
        op,
        "Equality"
            | "Inequality"
            | "CaseEquality"
            | "CaseInequality"
            | "LessThan"
            | "LessThanEqual"
            | "GreaterThan"
            | "GreaterThanEqual"
    )
}

fn binary_name(op: &str, signed: bool) -> Option<&'static str> {
    Some(match op {
        "BinaryAnd" => "&",
        "BinaryOr" => "|",
        "BinaryXor" => "^",
        "BinaryXnor" => "xnor",
        "Add" => "+",
        "Subtract" => "-",
        "Multiply" => "*",
        "Divide" => {
            if signed {
                "divs"
            } else {
                "/"
            }
        }
        "Mod" => {
            if signed {
                "mods"
            } else {
                "%"
            }
        }
        "LogicalShiftLeft" | "ArithmeticShiftLeft" => "<<",
        "LogicalShiftRight" => ">>",
        "ArithmeticShiftRight" => {
            if signed {
                "shrs"
            } else {
                ">>"
            }
        }
        "Equality" | "CaseEquality" => "==",
        "Inequality" | "CaseInequality" => "!=",
        "LessThan" => {
            if signed {
                "slt"
            } else {
                "<"
            }
        }
        "LessThanEqual" => {
            if signed {
                "sle"
            } else {
                "ule"
            }
        }
        "GreaterThan" => {
            if signed {
                "sgt"
            } else {
                ">"
            }
        }
        "GreaterThanEqual" => {
            if signed {
                "sge"
            } else {
                "uge"
            }
        }
        _ => return None,
    })
}

fn contextual(n: &Fact) -> bool {
    matches!(n.kind(), "BinaryOp" | "UnaryOp" | "ConditionalOp")
}

impl Module<'_> {
    // Recover widths before Slang's implicit casts at this configuration.
    // A wider sibling determines arithmetic width even in a narrow assignment.
    pub(super) fn natural_width(&self, id: Node) -> Width {
        let body = self.body;
        let n = &body[id];
        let op = n.text("op");
        let fixed = Width::Fixed(n.bits);
        match n.kind() {
            "Conversion" if n.flag("implicit") || n.text("cast") == "SignedCastExpression" => {
                self.natural_width(n.id("operand"))
            }
            "Conversion" => n.cast_width(&self.config.values).unwrap_or(fixed),
            "NamedValue" if !body[n.id("symbol")].is_parameter() => {
                self.config.bits(body, n.id("symbol"))
            }
            "Call" if n.sign_cast() => self.natural_width(n.ids("arguments").next().unwrap_or(0)),
            "UnbasedUnsizedIntegerLiteral" => BIT,
            "BinaryOp" if comparison(op) || matches!(op, "LogicalAnd" | "LogicalOr") => BIT,
            "BinaryOp" if op.contains("Shift") => self.natural_width(n.id("left")),
            "BinaryOp" | "ConditionalOp" => Width::common(
                &self.natural_width(n.id("left")),
                &self.natural_width(n.id("right")),
            ),
            "UnaryOp" if matches!(op, "BitwiseNot" | "Plus" | "Minus") => {
                self.natural_width(n.id("operand"))
            }
            "RangeSelect" if body.whole_vector(id) => self.natural_width(n.id("value")),
            "Replication" if body[n.id("count")].kind == "NamedValue" => {
                Width::Param(body[body[n.id("count")].id("symbol")].name().into())
            }
            _ => fixed,
        }
    }

    pub(super) fn named_value(&mut self, id: Node, width: Width) -> Result<Id> {
        let expr = &self.body[id];
        let symbol = expr.id("symbol");
        let sym = &self.body[symbol];
        let name = sym.name();
        if self.config.reusable() && self.config.params.contains(&symbol) {
            return Ok(self.graph.add("parameter", expr.bits, vec![json!(name)]));
        }
        if sym.is_parameter() {
            self.body.check_known(id, &mut self.checked)?;
            let n: BigInt = sym
                .text("value")
                .parse()
                .map_err(|_| sym.error("Expected an integral two-state parameter"))?;
            if width == Width::Fixed(sym.bits)
                && (sym.kind != "Parameter" || sym.flag("local"))
                && name.starts_with(|c: char| c.is_ascii_uppercase())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                && !matches!(name, "CIRCT" | "RHDL" | "BEGIN" | "END")
                && sym.text("path") == format!("{}.{name}", self.body.path)
            {
                let value = integer(&(n & mask(sym.bits)));
                self.constants.insert(name.into(), value.clone());
                return Ok(self.graph.add("literal", width, vec![value, json!(name)]));
            }
            return Ok(self.graph.literal(n, width));
        }
        let signal = self.signal_name(symbol)?;
        if let Some(&value) = self.controls.updates.reads.get(&signal) {
            return Ok(value);
        }
        self.reference(&signal)
    }

    pub(super) fn condition(&mut self, n: &Fact) -> Result<Id> {
        let conditions = n.list("conditions");
        let Some(condition) = conditions.first() else {
            return Err(n.error("Missing condition"));
        };
        let id = index(&condition[0]);
        if conditions.len() != 1 || condition[1] == true {
            return Err(self.body[id].error("Pattern matching is unsupported"));
        }
        let v = self.expr(id, None)?;
        Ok(self.graph.truth(v))
    }

    pub(super) fn select(&mut self, id: Node) -> Result<Id> {
        let body = self.body;
        let expr = &body[id];
        let value = &body[expr.id("value")];
        let (left, right) = value.bounds();
        let descending = left >= right;
        let extent = left.abs_diff(right) as usize + 1;
        let stride = value.bits / extent;
        if stride == 0 {
            return Err(expr.error("Empty packed dimension"));
        }
        let count = expr.bits / stride;
        let mut adjust = false;
        let selector = if expr.kind == "ElementSelect" {
            expr.id("selector")
        } else {
            let kind = expr.text("selection");
            let (selector, folded) = if kind == "Simple" {
                (expr.id("right"), expr.id("left"))
            } else {
                (expr.id("left"), expr.id("right"))
            };
            body.check_known(folded, &mut self.checked)?;
            if kind == "Simple" && body[folded].kind == "NamedValue" {
                self.expr(folded, None)?;
            }
            adjust = kind != "Simple" && ((kind == "IndexedDown") == descending);
            selector
        };
        let mut offset = self.expr(selector, None)?;
        let mut bits = self
            .graph
            .bits(offset)?
            .max(bit_length(extent.abs_diff(count)));
        if stride > 1 {
            bits = bits.max(bit_length(right.unsigned_abs() as usize)) + 1 + bit_length(stride - 1)
        }
        offset = self.graph.resize(offset, bits, body[selector].signed);
        if adjust {
            let delta = self.graph.literal(count.saturating_sub(1), bits);
            offset = self
                .graph
                .binary(if descending { "-" } else { "+" }, bits, offset, delta);
        }
        if !descending || right != 0 {
            let bound = self.graph.literal(right, bits);
            let (x, y) = if descending {
                (offset, bound)
            } else {
                (bound, offset)
            };
            offset = self.graph.binary("-", bits, x, y);
        }
        if stride > 1 {
            let factor = self.graph.literal(stride, bits);
            offset = self.graph.binary("*", bits, offset, factor);
        }
        Ok(offset)
    }

    pub(super) fn read_select(&mut self, id: Node) -> Result<Id> {
        let expr = &self.body[id];
        let base = expr.id("value");
        if self.config.reusable() && self.body.whole_vector(id) {
            return self.expr(base, None);
        }
        if self.body[base].flag("unpacked") {
            return self.array_read(id);
        }
        let mut value = self.expr(base, None)?;
        let offset = self.select(id)?;
        let low = if let Some(n) = self.graph.number(offset) {
            n.to_usize()
                .ok_or_else(|| expr.error("Invalid packed index"))?
        } else {
            value = self
                .graph
                .binary(">>", self.graph.width(value), value, offset);
            0
        };
        if !self.controls.split.is_empty() && self.graph.nodes[value].op == "cat" {
            return self.project(value, low, expr.bits);
        }
        self.graph.part(value, low, expr.bits)
    }

    pub(super) fn expr(&mut self, id: Node, context: Option<Width>) -> Result<Id> {
        let body = self.body;
        let expr = &body[id];
        let kind = expr.kind();
        let reusable = self.config.reusable();
        let width = if reusable && contextual(expr) {
            let natural = self.natural_width(id);
            if let Some(c) = &context {
                Width::common(c, &natural)
            } else {
                natural
            }
        } else {
            context.clone().unwrap_or(Width::Fixed(expr.bits))
        };
        if kind == "NamedValue" {
            return self.named_value(id, width);
        }
        if matches!(kind, "IntegerLiteral" | "UnbasedUnsizedIntegerLiteral") {
            let mut n: BigInt = expr
                .text("value")
                .parse()
                .map_err(|_| expr.error("Four-state X/Z literal in synthesizable logic"))?;
            if kind == "UnbasedUnsizedIntegerLiteral" && !n.is_zero() {
                n = -BigInt::one()
            }
            return Ok(self.graph.literal(n, width));
        }
        if !expr.fields["constant"].is_null() && (!reusable || kind == "StringLiteral") {
            body.check_known(id, &mut self.checked)?;
            let n: BigInt = expr.text("constant").parse().map_err(|_| {
                expr.error("Four-state X/Z or non-integral constant in synthesizable logic")
            })?;
            return Ok(self.graph.literal(n, width));
        }
        match kind {
            "Conversion" => {
                let operand = expr.id("operand");
                let source = &body[operand];
                if reusable && !expr.flag("implicit") {
                    let bits = expr
                        .cast_width(&self.config.values)
                        .ok_or_else(|| expr.error("Unsupported parameterized cast width"))?;
                    if expr.text("cast") == "SignedCastExpression" {
                        return self.expr(operand, None);
                    }
                    let v = self.expr(operand, Some(bits.clone()))?;
                    return Ok(self.graph.resize(v, bits, source.signed));
                }
                let propagate = expr.flag("implicit")
                    && (contextual(source)
                        || source.kind == "Conversion" && source.flag("implicit"));
                let assignment = reusable && expr.text("conversion") == "Implicit";
                let signed = source.signed && (expr.signed || assignment);
                let value = self.expr(operand, if propagate { context } else { None })?;
                Ok(self.graph.resize(value, width, signed))
            }
            "RangeSelect" | "ElementSelect" => self.read_select(id),
            "ConditionalOp" => {
                let test = self.condition(expr)?;
                let sizing = if reusable {
                    Some(width.clone())
                } else {
                    context
                };
                let flag = self.graph.number(test);
                let mut branch = |node: Node| -> Result<Id> {
                    let value = self.expr(node, sizing.clone())?;
                    Ok(self.graph.resize(value, width.clone(), body[node].signed))
                };
                if let Some(n) = flag {
                    return branch(expr.id(if n.is_zero() { "right" } else { "left" }));
                }
                let yes = branch(expr.id("left"))?;
                let no = branch(expr.id("right"))?;
                Ok(self.graph.mux(test, yes, no))
            }
            "BinaryOp" => self.binary_expr(expr, width),
            "UnaryOp" => {
                let op = expr.text("op");
                let operand = expr.id("operand");
                let mut value = if matches!(op, "BitwiseNot" | "Plus" | "Minus") {
                    let v = self.expr(operand, reusable.then(|| width.clone()))?;
                    self.graph.resize(v, width.clone(), body[operand].signed)
                } else {
                    self.expr(operand, None)?
                };
                Ok(match op {
                    "LogicalNot" => {
                        let v = self.graph.truth(value);
                        self.graph.negate(v)
                    }
                    "BitwiseNot" => self.graph.negate(value),
                    "Minus" => {
                        let zero = self.graph.literal(0, width.clone());
                        self.graph.binary("-", width, zero, value)
                    }
                    "Plus" => value,
                    _ => {
                        let reduce = match op {
                            "BitwiseAnd" | "BitwiseNand" => "and",
                            "BitwiseOr" | "BitwiseNor" => "or",
                            "BitwiseXor" | "BitwiseXnor" => "xor",
                            _ => return Err(expr.error(format!("Unsupported unary operator {op}"))),
                        };
                        value = self.graph.add(reduce, 1, vec![json!(value)]);
                        if matches!(op, "BitwiseNor" | "BitwiseNand" | "BitwiseXnor") {
                            self.graph.negate(value)
                        } else {
                            value
                        }
                    }
                })
            }
            "Concatenation" => {
                let mut values = vec![];
                for item in expr.ids("operands") {
                    if body[item].bits > 0 {
                        values.push(self.expr(item, None)?)
                    }
                }
                self.graph.cat(&values)
            }
            "Replication" => {
                let count = expr.id("count");
                if reusable && body[count].kind == "NamedValue" {
                    let name = body[body[count].id("symbol")].name();
                    let value = self.expr(expr.id("concat"), None)?;
                    let width = Width::Param(name.into());
                    if self.graph.number(value).is_some_and(|n| n.is_zero()) {
                        return Ok(self.graph.literal(0, width));
                    }
                    return Ok(self
                        .graph
                        .add("repeat", width, vec![json!(value), json!(name)]));
                }
                let count_value = self.expr(count, None)?;
                let n = self
                    .graph
                    .number(count_value)
                    .and_then(|v| v.to_usize())
                    .filter(|v| *v > 0)
                    .ok_or_else(|| expr.error("Replication requires a constant positive count"))?;
                let value = self.expr(expr.id("concat"), None)?;
                Ok(self
                    .graph
                    .add("repeat", expr.bits, vec![json!(value), json!(n)]))
            }
            "Call" if expr.sign_cast() => self.expr(
                expr.ids("arguments")
                    .next()
                    .ok_or("Missing sign cast argument")?,
                None,
            ),
            "Call" if !expr.flag("system") => self.function(expr),
            _ => Err(expr.error(format!("Unsupported expression {kind}"))),
        }
    }

    pub(super) fn binary_expr(&mut self, expr: &Fact, mut width: Width) -> Result<Id> {
        let op = expr.text("op");
        let a = expr.id("left");
        let b = expr.id("right");
        if matches!(op, "LogicalAnd" | "LogicalOr") {
            let l = self.expr(a, None)?;
            let l = self.graph.truth(l);
            let r = self.expr(b, None)?;
            let r = self.graph.truth(r);
            return Ok(self
                .graph
                .binary(if op == "LogicalAnd" { "&" } else { "|" }, 1, l, r));
        }
        if op == "Power" {
            if let Width::Fixed(bits) = width {
                let l = self.expr(a, None)?;
                let r = self.expr(b, None)?;
                if let (Some(x), Some(y)) = (self.graph.number(l), self.graph.number(r)) {
                    let power = x.modpow(&y, &(BigInt::one() << bits));
                    return Ok(self.graph.literal(power, bits));
                }
            }
        }
        let name = binary_name(op, self.body[a].signed)
            .ok_or_else(|| expr.error(format!("Unsupported binary operator {op}")))?;
        if matches!(op, "CaseEquality" | "CaseInequality")
            && ![a, b]
                .iter()
                .any(|&v| !matches!(self.body[v].text("constant"), "" | "unknown"))
        {
            return Err(expr.error("Four-state comparison requires known two-state data"));
        }
        let sizing = if self.config.reusable() {
            if comparison(op) {
                width = BIT;
                Some(Width::common(
                    &self.natural_width(a),
                    &self.natural_width(b),
                ))
            } else {
                Some(width.clone())
            }
        } else {
            None
        };
        let shift = op.contains("Shift");
        let mut left = self.expr(a, sizing.clone())?;
        let mut right = self.expr(b, if shift { None } else { sizing.clone() })?;
        if let Some(bits) = sizing {
            left = self.graph.resize(left, bits.clone(), self.body[a].signed);
            if !shift {
                right = self.graph.resize(right, bits, self.body[b].signed)
            }
        }
        if name == "shrs" {
            let bits = Width::common(&width, &self.graph.width(right));
            if bits != width {
                left = self.graph.resize(left, bits.clone(), true);
                let shifted = self.graph.binary("shrs", bits, left, right);
                return Ok(self.graph.resize(shifted, width, false));
            }
        }
        Ok(self.graph.binary(name, width, left, right))
    }
}
