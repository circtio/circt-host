//! Shared expressions are walked in iterative postorder. Materialize a
//! multiply-used result exactly once, and limit the size of inlined text.
use crate::emit::{integer, wrap, Emitter, Result};
use crate::{valid_width, Binding, Expr, Id, Statement, Width};
use num_bigint::Sign;
use std::collections::HashSet;
use std::fmt::Write;

const INLINE_BYTES: usize = 512;

pub fn literal(value: &str, width: Width) -> Result<String> {
    if !valid_width(width) {
        return Err(format!("Invalid FIRRTL literal width {width}"));
    }
    if let Ok(n) = value.parse::<u64>() {
        let n = if width >= 64 {
            n
        } else {
            n & ((1u64 << width) - 1)
        };
        return Ok(format!("UInt<{width}>({n})"));
    }
    Ok(format!("UInt<{width}>({})", wrap(integer(value)?, width)?))
}

pub fn resize(value: String, from: Width, to: Width) -> Result<String> {
    if from == 0 || to == 0 {
        return Err(format!("Invalid FIRRTL width change {from} to {to}"));
    }
    Ok(match from.cmp(&to) {
        std::cmp::Ordering::Equal => value,
        std::cmp::Ordering::Less => format!("pad({value}, {to})"),
        std::cmp::Ordering::Greater => format!("bits({value}, {}, 0)", to - 1),
    })
}

impl Emitter<'_> {
    pub fn validate_graph(&self) -> Result<()> {
        let mut stack = Vec::new();
        for (index, expr) in self.m.exprs.iter().enumerate() {
            if !valid_width(expr.width()) {
                return Err(format!("Invalid FIRRTL expression width {}", expr.width()));
            }
            if matches!(expr, Expr::AndInverter(..)) {
                return Err("Synth and-inverter nodes cannot be emitted as FIRRTL".into());
            }
            if let Expr::Unary(_, op, _) = expr {
                if !matches!(
                    op.as_str(),
                    "~" | "-" | "-@" | "!" | "reduce_and" | "reduce_or" | "reduce_xor" | "^"
                ) {
                    return Err(format!("Unsupported FIRRTL unary operator {op:?}"));
                }
            }
            expr.push_inputs(&mut stack);
            if let Expr::Case(_, selector, arms, _) = expr {
                stack.push(*selector);
                stack.extend(arms.iter().map(|(_, branch)| *branch));
            }
            for source in stack.drain(..) {
                if source >= index {
                    return Err(format!(
                        "Invalid operand {source} for expression {index} in {}",
                        self.m.name
                    ));
                }
            }
            if let Expr::Binary(_, op, a, b) = expr {
                crate::infix_width(op, self.m.exprs[*a].width(), self.m.exprs[*b].width())?;
            }
        }
        // Check statement operands before the builder creates any
        // implicit casts or register holds. These IDs are client-local.
        let mut statements: Vec<_> = self
            .m
            .processes
            .iter()
            .flat_map(|p| &p.statements)
            .collect();
        while let Some(stmt) = statements.pop() {
            match stmt {
                Statement::Assign(a) => self.m.check_id(a.expr)?,
                Statement::When { condition, yes, no } => {
                    self.m.check_id(*condition)?;
                    statements.extend(yes);
                    statements.extend(no);
                }
            }
        }
        for p in &self.m.write_ports {
            for id in [p.addr, p.data, p.enable] {
                self.m.check_id(id)?;
            }
        }
        for p in &self.m.sync_read_ports {
            self.m.check_id(p.addr)?;
            if let Some(id) = p.enable {
                self.m.check_id(id)?;
            }
        }
        Ok(())
    }

    pub fn references(&self, root: Id, name: &str) -> bool {
        let mut seen = HashSet::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if matches!(&self.m.exprs[id], Expr::Signal(_, raw) if raw == name) {
                return true;
            }
            self.m.exprs[id].push_inputs(&mut stack);
        }
        false
    }

    pub fn preferred_driver(&mut self, target: &str, mut values: Vec<Id>) -> Result<Id> {
        if values.len() == 1 {
            return Ok(values[0]);
        }
        let other = values
            .iter()
            .copied()
            .filter(|id| !self.references(*id, target))
            .collect::<Vec<_>>();
        if !other.is_empty() {
            values = other;
        }
        let nonzero = values
            .iter()
            .copied()
            .filter(|id| !matches!(&self.m.exprs[*id], Expr::Literal(_, v) if v == "0"))
            .collect::<Vec<_>>();
        if !nonzero.is_empty() {
            values = nonzero;
        }
        let mut nonliteral = values
            .iter()
            .copied()
            .filter(|id| !matches!(self.m.exprs[*id], Expr::Literal(..)));
        if let Some(id) = nonliteral.next() {
            if nonliteral.next().is_none() && self.m.exprs[id].width() > 1 {
                return Ok(id);
            }
        }
        let width = self.width(target)?;
        let mut iter = values.into_iter();
        let Some(first) = iter.next() else {
            return Err(format!("No drivers for {target}"));
        };
        Ok(iter.fold(first, |a, b| {
            self.m.expr(Expr::Binary(width, "|".into(), a, b))
        }))
    }

    pub fn index_values(&mut self) -> Result<Vec<Id>> {
        let count = self.m.exprs.len();
        self.uses = vec![0; count];
        self.texts = vec![None; count];
        let mut roots = Vec::new();
        for (target, id) in &self.assigns {
            roots.push(*id);
            if let Some(origin) = self.origin(target) {
                self.expr_origins.insert(*id, origin);
            }
        }
        roots.extend(self.state.values().map(|s| s.value));
        for write in &self.m.write_ports {
            roots.extend([write.addr, write.data, write.enable]);
        }
        for instance in &self.m.instances {
            for binding in instance.connections.values() {
                if let Binding::Value(id) = binding {
                    roots.push(*id);
                }
            }
        }
        let mut reads = Vec::new();
        let mut stack = Vec::new();
        for root in roots {
            stack.push(root);
            while let Some(id) = stack.pop() {
                // Bitwise-complemented IDs are leave frames, always outside
                // the range of a Vec. No stack recursion on deep decode logic.
                if id >= count {
                    if matches!(self.m.exprs[!id], Expr::MemoryRead(..)) {
                        reads.push(!id);
                    }
                    continue;
                }
                if matches!(self.m.exprs[id], Expr::Literal(..) | Expr::Signal(..)) {
                    continue;
                }
                self.uses[id] += 1;
                if self.uses[id] > 1 {
                    continue;
                }
                stack.push(!id);
                self.m.exprs[id].push_inputs(&mut stack);
            }
        }
        Ok(reads)
    }

    pub fn signal(&self, name: &str, width: Width) -> Result<String> {
        resize(self.name(name)?.to_string(), self.width(name)?, width)
    }

    fn bind(&mut self, id: Id, text: String) -> Result<String> {
        let name = self.fresh("_expr")?;
        let loc = if self.uses[id] == 1 {
            let origin = self.expr_origins.get(&id).cloned();
            self.loc(origin.as_ref())
        } else {
            String::new()
        };
        writeln!(&mut self.lines, "    node {name} = {text}{loc}").unwrap();
        Ok(name)
    }

    fn value(&mut self, root: Id) -> Result<String> {
        match &self.m.exprs[root] {
            Expr::Signal(w, name) => return self.signal(name, *w),
            Expr::Literal(w, n) => return literal(n, *w),
            _ => (),
        }
        if let Some(text) = &self.texts[root] {
            return Ok(text.clone());
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if id >= self.m.exprs.len() {
                let id = !id;
                let mut text = self.render(id)?;
                if self.uses[id] > 1 || text.len() > INLINE_BYTES {
                    text = self.bind(id, text)?;
                }
                self.texts[id] = Some(text);
            } else if self.texts[id].is_none()
                && !matches!(self.m.exprs[id], Expr::Literal(..) | Expr::Signal(..))
            {
                stack.push(!id);
                self.m.exprs[id].push_inputs(&mut stack);
            }
        }
        Ok(self.texts[root].as_ref().unwrap().clone())
    }

    pub fn resized(&mut self, id: Id, bits: Width) -> Result<String> {
        resize(self.value(id)?, self.m.exprs[id].width(), bits)
    }

    fn render(&mut self, id: Id) -> Result<String> {
        use Expr::*;
        match self.m.exprs[id].clone() {
            Signal(..) | Literal(..) | Infix(..) | AndInverter(..) => unreachable!(),
            Resize(w, arg) => self.resized(arg, w),
            Unary(w, op, x) => self.unary(w, &op, x),
            Binary(w, op, a, b) => self.binary(w, &op, a, b),
            Mux(w, c, a, b) => {
                let mut condition = self.value(c)?;
                if self.m.exprs[c].width() > 1 {
                    condition = format!(
                        "neq({condition}, {})",
                        literal("0", self.m.exprs[c].width())?
                    );
                }
                Ok(format!(
                    "mux({condition}, {}, {})",
                    self.resized(a, w)?,
                    self.resized(b, w)?
                ))
            }
            Slice(w, arg, low) => {
                let source = self.m.exprs[arg].width();
                if low >= source {
                    return literal("0", w);
                }
                let bits = w.min(source - low);
                resize(
                    format!("bits({}, {}, {low})", self.value(arg)?, low + bits - 1),
                    bits,
                    w,
                )
            }
            Concat(w, parts) => {
                if parts.is_empty() {
                    return literal("0", w);
                }
                if parts.len() == 1 {
                    return self.resized(parts[0], w);
                }
                let mut total = 0u32;
                let mut items = Vec::with_capacity(parts.len());
                for part in parts {
                    total = total
                        .checked_add(self.m.exprs[part].width())
                        .ok_or("FIRRTL concatenation too wide")?;
                    items.push(self.value(part)?);
                }
                resize(format!("cat({})", items.join(", ")), total, w)
            }
            Case(w, sel, arms, default) => {
                let mut text = if let Some(id) = default {
                    self.resized(id, w)?
                } else {
                    literal("0", w)?
                };
                if arms.is_empty() {
                    return Ok(text);
                }
                let selector = self.value(sel)?;
                let sw = self.m.exprs[sel].width();
                for (keys, branch) in arms.into_iter().rev() {
                    if keys.is_empty() {
                        continue;
                    }
                    let arm = self.resized(branch, w)?;
                    for key in keys {
                        let n = integer(&key)?;
                        if n.sign() == Sign::Minus || n.bits() > sw as u64 {
                            continue;
                        }
                        text =
                            format!("mux(eq({selector}, {}), {arm}, {text})", literal(&key, sw)?);
                        if text.len() > INLINE_BYTES {
                            text = self.bind(id, text)?;
                        }
                    }
                }
                Ok(text)
            }
            MemoryRead(_, name, _) => self
                .read_data
                .get(&id)
                .cloned()
                .ok_or_else(|| format!("Undeclared FIRRTL memory {name}")),
        }
    }

    fn unary(&mut self, w: Width, op: &str, x: Id) -> Result<String> {
        match op {
            "~" => Ok(format!("not({})", self.resized(x, w)?)),
            "-" | "-@" => resize(
                format!("sub({}, {})", literal("0", w)?, self.resized(x, w)?),
                w + 1,
                w,
            ),
            "!" => resize(format!("not(orr({}))", self.value(x)?), 1, w),
            "reduce_and" | "reduce_or" | "reduce_xor" | "^" => {
                let name = match op {
                    "reduce_and" => "andr",
                    "reduce_or" => "orr",
                    _ => "xorr",
                };
                resize(format!("{name}({})", self.value(x)?), 1, w)
            }
            _ => Err(format!("Unsupported FIRRTL unary operator {op:?}")),
        }
    }

    fn binary(&mut self, w: Width, op: &str, a: Id, b: Id) -> Result<String> {
        let aw = self.m.exprs[a].width();
        let bw = self.m.exprs[b].width();
        let common = aw.max(bw);
        match op {
            "==" | "!=" | "<" | "<=" | ">" | ">=" | "slt" | "sle" | "sgt" | "sge" => {
                let name = match op {
                    "==" => "eq",
                    "!=" => "neq",
                    "<" | "slt" => "lt",
                    "<=" | "sle" => "leq",
                    ">" | "sgt" => "gt",
                    _ => "geq",
                };
                let negative_literal = |id: Id| {
                    matches!(&self.m.exprs[id], Expr::Literal(_, raw)
                        if raw.starts_with('-') && raw[1..].bytes().any(|n| n != b'0'))
                };
                let signed = op.starts_with('s')
                    || (matches!(op, "<" | "<=" | ">" | ">=")
                        && (negative_literal(a) || negative_literal(b)));
                let expression = if signed {
                    format!(
                        "{name}(asSInt({}), asSInt({}))",
                        self.value(a)?,
                        self.resized(b, aw)?
                    )
                } else {
                    format!("{name}({}, {})", self.value(a)?, self.value(b)?)
                };
                resize(expression, 1, w)
            }
            "&" | "|" | "^" | "+" | "*" => {
                let (name, output) = match op {
                    "&" => ("and", common),
                    "|" => ("or", common),
                    "^" => ("xor", common),
                    "+" => ("add", common + 1),
                    _ => ("mul", aw + bw),
                };
                resize(
                    format!("{name}({}, {})", self.value(a)?, self.value(b)?),
                    output,
                    w,
                )
            }
            "-" => {
                let n = common.max(w - 1);
                resize(
                    format!("sub({}, {})", self.resized(a, n)?, self.resized(b, n)?),
                    n + 1,
                    w,
                )
            }
            "/" | "%" | "divs" | "mods" => {
                let signed = matches!(op, "divs" | "mods");
                let quotient = matches!(op, "/" | "divs");
                let name = if quotient { "div" } else { "rem" };
                let lhs = self.value(a)?;
                let divisor = self.resized(b, if signed { aw } else { bw })?;
                let (expr, width) = if signed {
                    (
                        format!("asUInt({name}(asSInt({lhs}), asSInt({divisor})))"),
                        aw + u32::from(quotient),
                    )
                } else {
                    (
                        format!("{name}({lhs}, {divisor})"),
                        if quotient { aw } else { aw.min(bw) },
                    )
                };
                let result = resize(expr, width, w)?;
                Ok(format!(
                    "mux(orr({divisor}), {result}, {})",
                    literal("0", w)?
                ))
            }
            "<<" | ">>" | ">>>" => {
                let mut count = b;
                while let Expr::Resize(w, x) = self.m.exprs[count] {
                    if w <= self.m.exprs[x].width() {
                        break;
                    }
                    count = x;
                }
                let width = self.m.exprs[count].width();
                let mut amount = self.value(count)?;
                let limit = if op == "<<" { w } else { aw };
                if width > limit {
                    let bits = Width::BITS - limit.leading_zeros();
                    let bound = limit.to_string();
                    let narrowed = resize(amount.clone(), width, bits)?;
                    amount = format!(
                        "mux(geq({amount}, {}), {}, {narrowed})",
                        literal(&bound, width)?,
                        literal(&bound, bits)?
                    );
                }
                if op == "<<" {
                    return Ok(format!("dshlw({}, {amount})", self.resized(a, w)?));
                }
                let lhs = self.value(a)?;
                let expr = if op == ">>>" {
                    format!("asUInt(dshr(asSInt({lhs}), {amount}))")
                } else {
                    format!("dshr({lhs}, {amount})")
                };
                resize(expr, aw, w)
            }
            _ => Err(format!("Unsupported FIRRTL binary operator {op:?}")),
        }
    }
}
