//! Reconstruct single next-value expressions for conditional updates.
//! A missing branch holds the prior value, never a synthesized reset.
use super::{Group, Hints, Result};
use circt_builder::{Expr, Id, Module, Process, Statement, Width};
use indexmap::{IndexMap, IndexSet};
use num_bigint::BigInt;
use std::collections::HashMap;

type State = IndexMap<String, Id>;

pub(super) struct Updates<'a> {
    original: &'a [Expr],
    widths: &'a IndexMap<String, Width>,
    pub generated: Vec<Expr>,
}

#[derive(Clone, Copy, PartialEq)]
enum Guard {
    Clock,
    Zero,
    Other,
}

impl<'a> Updates<'a> {
    pub fn new(module: &'a Module, widths: &'a IndexMap<String, Width>) -> Self {
        Self {
            original: &module.exprs,
            widths,
            generated: vec![],
        }
    }

    fn expr(&self, id: Id) -> &Expr {
        self.original
            .get(id)
            .unwrap_or_else(|| &self.generated[id - self.original.len()])
    }

    fn append(&mut self, expr: Expr) -> Id {
        let id = self.original.len() + self.generated.len();
        self.generated.push(expr);
        id
    }

    fn extend(&mut self, id: Id, bits: Width) -> Id {
        if self.expr(id).width() == bits {
            id
        } else {
            self.append(Expr::Resize(bits, id))
        }
    }

    fn branch(
        &mut self,
        stmts: &[Statement],
        state: &mut State,
        depth: usize,
    ) -> Result<IndexSet<String>> {
        if depth > 256 {
            return Err("Sequential control nesting exceeds 256".into());
        }
        let mut touched = IndexSet::new();
        for stmt in stmts {
            match stmt {
                Statement::Assign(a) => {
                    state.insert(a.target.clone(), a.expr);
                    touched.insert(a.target.clone());
                }
                Statement::When { condition, yes, no } => {
                    let mut high = state.clone();
                    let mut low = state.clone();
                    let mut targets = self.branch(yes, &mut high, depth + 1)?;
                    targets.extend(self.branch(no, &mut low, depth + 1)?);
                    for name in targets {
                        let mut bits = self.widths.get(&name).copied().unwrap_or(1);
                        for map in [&high, &low, &*state] {
                            if let Some(id) = map.get(&name) {
                                bits = bits.max(self.expr(*id).width());
                            }
                        }
                        let (a, b) = match (high.get(&name), low.get(&name)) {
                            (Some(a), Some(b)) => (*a, *b),
                            (Some(a), None) => (*a, self.append(Expr::Signal(bits, name.clone()))),
                            (None, Some(b)) => (self.append(Expr::Signal(bits, name.clone())), *b),
                            (None, None) => return Err(format!("No update found for {name}")),
                        };
                        let a = self.extend(a, bits);
                        let b = self.extend(b, bits);
                        let id = self.append(Expr::Mux(bits, *condition, a, b));
                        state.insert(name.clone(), id);
                        touched.insert(name);
                    }
                }
            }
        }
        Ok(touched)
    }

    fn signal(&self, id: Id, name: &str) -> bool {
        matches!(self.expr(id),Expr::Signal(_,n) if n==name)
    }

    fn literal(&self, id: Id, value: &str) -> bool {
        matches!(self.expr(id),Expr::Literal(_,v) if v==value)
    }

    // Traverse shared guards once. Deep mux and clock trees are common
    // after lowering, and must not consume the interpreter's stack.
    fn classify(&self, root: Id, clock: &str, cache: &mut HashMap<Id, Guard>) -> Guard {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if cache.contains_key(&id) {
                continue;
            }
            let kind = match self.expr(id) {
                Expr::Signal(_, name) if name == clock => Guard::Clock,
                Expr::Literal(_, value) if value == "0" => Guard::Zero,
                Expr::Mux(_, cond, a, b) if self.literal(*a, "1") && self.literal(*b, "0") => {
                    if let Some(kind) = cache.get(cond) {
                        *kind
                    } else {
                        stack.extend([id, *cond]);
                        continue;
                    }
                }
                Expr::Binary(_, op, a, b) | Expr::Infix(_, op, a, b) if op == "&" || op == "|" => {
                    let (Some(left), Some(right)) = (cache.get(a), cache.get(b)) else {
                        stack.extend([id, *b, *a]);
                        continue;
                    };
                    match (op.as_str(), left, right) {
                        ("&", Guard::Zero, _)
                        | ("&", _, Guard::Zero)
                        | ("|", Guard::Zero, Guard::Zero) => Guard::Zero,
                        ("|", Guard::Clock, Guard::Clock | Guard::Zero)
                        | ("|", Guard::Zero, Guard::Clock) => Guard::Clock,
                        ("&", Guard::Clock, _) if self.literal(*b, "1") => Guard::Clock,
                        ("&", _, Guard::Clock) if self.literal(*a, "1") => Guard::Clock,
                        _ => Guard::Other,
                    }
                }
                _ => Guard::Other,
            };
            cache.insert(id, kind);
        }
        cache[&root]
    }

    fn unguard(
        &self,
        mut id: Id,
        target: &str,
        process: &Process,
        reset_value: &str,
        guards: &mut HashMap<Id, Guard>,
    ) -> Result<Id> {
        if let Some(clock) = &process.clock {
            while let Expr::Mux(_, cond, yes, no) = self.expr(id) {
                if !self.signal(*no, target) || self.classify(*cond, clock, guards) != Guard::Clock
                {
                    break;
                }
                id = *yes;
            }
            while let Expr::Mux(_, cond, yes, no) = self.expr(id) {
                if !self.literal(*no, reset_value)
                    || self.classify(*cond, clock, guards) != Guard::Clock
                {
                    break;
                }
                id = *yes;
            }
        }
        let Some(reset) = &process.reset else {
            return Ok(id);
        };
        let mut active_low = process.reset_active_low;
        match self.expr(id) {
            Expr::Mux(bits, cond, a, b) => {
                let mut guard = *cond;
                if let Expr::Binary(1, op, left, right) | Expr::Infix(1, op, left, right) =
                    self.expr(guard)
                {
                    if op == "^" {
                        let (value, mask) = if matches!(self.expr(*left), Expr::Literal(..)) {
                            (*right, *left)
                        } else {
                            (*left, *right)
                        };
                        if let Expr::Literal(_, v) = self.expr(mask) {
                            if parse(v)?.bit(0) {
                                guard = value;
                                active_low = !active_low;
                            }
                        }
                    }
                }
                if self.signal(guard, reset) {
                    let (clear, data) = if active_low { (*b, *a) } else { (*a, *b) };
                    if let Expr::Literal(n, v) = self.expr(clear) {
                        if n == bits {
                            let diff = parse(v)? ^ parse(reset_value)?;
                            if diff
                                .trailing_zeros()
                                .is_none_or(|zeros| zeros >= u64::from(*bits))
                            {
                                return Ok(data);
                            }
                        }
                    }
                }
            }
            Expr::Binary(_, op, left, right) | Expr::Infix(_, op, left, right)
                if active_low && op == "&" =>
            {
                if self.signal(*left, reset) {
                    return Ok(*right);
                }
                if self.signal(*right, reset) {
                    return Ok(*left);
                }
            }
            _ => (),
        }
        Ok(id)
    }

    pub fn group(
        &mut self,
        index: usize,
        process: &Process,
        hints: &Hints,
    ) -> Result<Option<Group>> {
        let mut updates = State::new();
        self.branch(&process.statements, &mut updates, 0)?;
        if updates.is_empty() {
            return Ok(None);
        }
        let mut reset_values = process.reset_values.clone();
        for name in updates.keys() {
            if let Some(reset) = hints.register_resets.get(name) {
                reset_values
                    .entry(name.clone())
                    .or_insert_with(|| reset.clone());
            }
        }
        if process.reset.is_some() && reset_values.is_empty() {
            reset_values.extend(updates.keys().map(|s| (s.clone(), "0".into())));
        }
        let mut guards = HashMap::new();
        for (name, id) in &mut updates {
            let reset = reset_values.get(name).map(String::as_str).unwrap_or("0");
            *id = self.unguard(*id, name, process, reset, &mut guards)?;
        }
        Ok(Some(Group {
            process: index,
            assignments: updates,
            reset_values,
        }))
    }
}

fn parse(value: &str) -> Result<BigInt> {
    value
        .parse::<BigInt>()
        .map_err(|_| format!("Invalid reset literal {value:?}"))
}
