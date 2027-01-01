//! Normalize legacy fixed-width operations into the shared typed construction DAG.
//! The adapter chooses explicit casts and truncations for the legacy arithmetic
//! rules. Naming and materialization of common subexpressions belong to the writer.
use crate::common::{integer, wrap, Result};
use crate::normalize::{uint, Adapter};
use crate::typed::Operation;
use crate::{valid_width, Binding, Expr, Id, Width};
use num_bigint::Sign;
use std::collections::HashSet;

impl Adapter<'_> {
    pub fn literal(&mut self, value: &str, width: Width) -> Result<Id> {
        if !valid_width(width) {
            return Err(format!("Invalid FIRRTL literal width {width}"));
        }
        let value = if let Ok(n) = value.parse::<u64>() {
            (if width >= 64 {
                n
            } else {
                n & ((1u64 << width) - 1)
            })
            .to_string()
        } else {
            wrap(integer(value)?, width)?.to_string()
        };
        Ok(self.item(
            Operation::Literal {
                r#type: uint(width),
                value,
            },
            None,
        ))
    }

    pub fn prim(&mut self, name: &str, args: Vec<Id>, params: Vec<u32>) -> Id {
        self.item(
            Operation::Prim {
                name: name.into(),
                args,
                params,
                signed: false,
            },
            None,
        )
    }

    pub fn resize(&mut self, value: Id, from: Width, to: Width) -> Result<Id> {
        if from == 0 || to == 0 {
            return Err(format!("Invalid FIRRTL width change {from} to {to}"));
        }
        Ok(match from.cmp(&to) {
            std::cmp::Ordering::Equal => value,
            std::cmp::Ordering::Less => self.prim("pad", vec![value], vec![to]),
            std::cmp::Ordering::Greater => self.prim("bits", vec![value], vec![to - 1, 0]),
        })
    }

    // A balanced tree bounds expression depth even for very wide address decoders.
    fn concat(&mut self, items: &[Id]) -> Id {
        if items.len() == 1 {
            return items[0];
        }
        let (high, low) = items.split_at(items.len() / 2);
        let high = self.concat(high);
        let low = self.concat(low);
        self.prim("cat", vec![high, low], vec![])
    }

    pub fn validate_graph(&self) -> Result<()> {
        self.m.validate_expressions()?;
        for expr in &self.m.exprs {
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
            if let Expr::Binary(_, op, a, b) = expr {
                crate::infix_width(op, self.m.exprs[*a].width(), self.m.exprs[*b].width())?;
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

    // Find live reads before building the data and address connections. Memory
    // ports must be declared before reads of their outputs can be normalized.
    pub fn index_values(&mut self) -> Result<Vec<Id>> {
        let count = self.m.exprs.len();
        self.values = vec![None; count];
        let mut seen = vec![false; count];
        let mut roots = self.assigns.values().copied().collect::<Vec<_>>();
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
                // Complemented IDs are leave frames outside the range of a Vec.
                if id >= count {
                    if matches!(self.m.exprs[!id], Expr::MemoryRead(..)) {
                        reads.push(!id);
                    }
                } else if !seen[id] {
                    seen[id] = true;
                    stack.push(!id);
                    self.m.exprs[id].push_inputs(&mut stack);
                }
            }
        }
        Ok(reads)
    }

    pub fn signal(&mut self, name: &str, width: Width) -> Result<Id> {
        let value = self.raw_signal(name)?;
        self.resize(value, self.width(name)?, width)
    }

    // IDs in the source graph and the typed operations have separate numbering.
    // Visit each input once in postorder without recursing on deep decode logic.
    fn value(&mut self, root: Id) -> Result<Id> {
        if let Some(value) = self.values[root] {
            return Ok(value);
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if id >= self.values.len() {
                let id = !id;
                self.values[id] = Some(self.lower_expr(id)?);
            } else if self.values[id].is_none() {
                stack.push(!id);
                self.m.exprs[id].push_inputs(&mut stack);
            }
        }
        Ok(self.values[root].unwrap())
    }

    pub fn resized(&mut self, id: Id, bits: Width) -> Result<Id> {
        let value = self.value(id)?;
        self.resize(value, self.m.exprs[id].width(), bits)
    }

    fn lower_expr(&mut self, id: Id) -> Result<Id> {
        use Expr::*;
        match self.m.exprs[id].clone() {
            Signal(w, name) => self.signal(&name, w),
            Literal(w, value) => self.literal(&value, w),
            Infix(..) | AndInverter(..) => unreachable!(),
            Resize(w, arg) => self.resized(arg, w),
            Unary(w, op, x) => self.unary(w, &op, x),
            Binary(w, op, a, b) => self.binary(w, &op, a, b),
            Mux(w, c, a, b) => {
                let mut condition = self.value(c)?;
                let cw = self.m.exprs[c].width();
                if cw > 1 {
                    let zero = self.literal("0", cw)?;
                    condition = self.prim("neq", vec![condition, zero], vec![]);
                }
                let yes = self.resized(a, w)?;
                let no = self.resized(b, w)?;
                Ok(self.prim("mux", vec![condition, yes, no], vec![]))
            }
            Slice(w, arg, low) => {
                let source = self.m.exprs[arg].width();
                if low >= source {
                    return self.literal("0", w);
                }
                let bits = w.min(source - low);
                let arg = self.value(arg)?;
                let slice = self.prim("bits", vec![arg], vec![low + bits - 1, low]);
                self.resize(slice, bits, w)
            }
            Concat(w, parts) => {
                if parts.is_empty() {
                    return self.literal("0", w);
                }
                let mut total = 0u32;
                let mut items = Vec::with_capacity(parts.len());
                for part in parts {
                    total = total
                        .checked_add(self.m.exprs[part].width())
                        .ok_or("FIRRTL concatenation too wide")?;
                    items.push(self.value(part)?);
                }
                let value = self.concat(&items);
                self.resize(value, total, w)
            }
            Case(w, sel, arms, default) => {
                let mut result = if let Some(id) = default {
                    self.resized(id, w)?
                } else {
                    self.literal("0", w)?
                };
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
                        let key = self.literal(&key, sw)?;
                        let match_key = self.prim("eq", vec![selector, key], vec![]);
                        result = self.prim("mux", vec![match_key, arm, result], vec![]);
                    }
                }
                Ok(result)
            }
            MemoryRead(_, name, _) => self
                .read_data
                .get(&id)
                .copied()
                .ok_or_else(|| format!("Undeclared FIRRTL memory {name}")),
        }
    }

    fn unary(&mut self, w: Width, op: &str, x: Id) -> Result<Id> {
        match op {
            "~" => {
                let x = self.resized(x, w)?;
                Ok(self.prim("not", vec![x], vec![]))
            }
            "-" | "-@" => {
                let zero = self.literal("0", w)?;
                let x = self.resized(x, w)?;
                let diff = self.prim("sub", vec![zero, x], vec![]);
                self.resize(diff, w + 1, w)
            }
            "!" | "reduce_and" | "reduce_or" | "reduce_xor" | "^" => {
                let name = match op {
                    "reduce_and" => "andr",
                    "!" | "reduce_or" => "orr",
                    _ => "xorr",
                };
                let x = self.value(x)?;
                let mut result = self.prim(name, vec![x], vec![]);
                if op == "!" {
                    result = self.prim("not", vec![result], vec![]);
                }
                self.resize(result, 1, w)
            }
            _ => Err(format!("Unsupported FIRRTL unary operator {op:?}")),
        }
    }

    fn binary(&mut self, w: Width, op: &str, a: Id, b: Id) -> Result<Id> {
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
                let lhs = self.value(a)?;
                let args = if signed {
                    let rhs = self.resized(b, aw)?;
                    vec![
                        self.prim("asSInt", vec![lhs], vec![]),
                        self.prim("asSInt", vec![rhs], vec![]),
                    ]
                } else {
                    vec![lhs, self.value(b)?]
                };
                let result = self.prim(name, args, vec![]);
                self.resize(result, 1, w)
            }
            "&" | "|" | "^" | "+" | "*" => {
                let (name, output) = match op {
                    "&" => ("and", common),
                    "|" => ("or", common),
                    "^" => ("xor", common),
                    "+" => ("add", common + 1),
                    _ => ("mul", aw + bw),
                };
                let args = vec![self.value(a)?, self.value(b)?];
                let result = self.prim(name, args, vec![]);
                self.resize(result, output, w)
            }
            "-" => {
                let n = common.max(w - 1);
                let args = vec![self.resized(a, n)?, self.resized(b, n)?];
                let diff = self.prim("sub", args, vec![]);
                self.resize(diff, n + 1, w)
            }
            "/" | "%" | "divs" | "mods" => {
                let signed = matches!(op, "divs" | "mods");
                let quotient = matches!(op, "/" | "divs");
                let name = if quotient { "div" } else { "rem" };
                let lhs = self.value(a)?;
                let divisor = self.resized(b, if signed { aw } else { bw })?;
                let (expr, width) = if signed {
                    let lhs = self.prim("asSInt", vec![lhs], vec![]);
                    let rhs = self.prim("asSInt", vec![divisor], vec![]);
                    let result = self.prim(name, vec![lhs, rhs], vec![]);
                    (
                        self.prim("asUInt", vec![result], vec![]),
                        aw + u32::from(quotient),
                    )
                } else {
                    (
                        self.prim(name, vec![lhs, divisor], vec![]),
                        if quotient { aw } else { aw.min(bw) },
                    )
                };
                let result = self.resize(expr, width, w)?;
                let nonzero = self.prim("orr", vec![divisor], vec![]);
                let zero = self.literal("0", w)?;
                Ok(self.prim("mux", vec![nonzero, result, zero], vec![]))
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
                    let narrowed = self.resize(amount, width, bits)?;
                    let full = self.literal(&bound, width)?;
                    let short = self.literal(&bound, bits)?;
                    let saturated = self.prim("geq", vec![amount, full], vec![]);
                    amount = self.prim("mux", vec![saturated, short, narrowed], vec![]);
                }
                if op == "<<" {
                    let lhs = self.resized(a, w)?;
                    return Ok(self.prim("dshlw", vec![lhs, amount], vec![]));
                }
                let lhs = self.value(a)?;
                let expr = if op == ">>>" {
                    let signed = self.prim("asSInt", vec![lhs], vec![]);
                    let shift = self.prim("dshr", vec![signed, amount], vec![]);
                    self.prim("asUInt", vec![shift], vec![])
                } else {
                    self.prim("dshr", vec![lhs, amount], vec![])
                };
                self.resize(expr, aw, w)
            }
            _ => Err(format!("Unsupported FIRRTL binary operator {op:?}")),
        }
    }
}
