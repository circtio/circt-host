//! Rules for operators written without explicit operand sizes. A frontend
//! can calculate the visible result width while running its generator, but
//! the builder checks it before inserting any operand or result casts.
use crate::{Expr, Id, Module, Width};

/// Result width visible in a generator before assigning to a destination.
pub fn infix_width(op: &str, left: Width, right: Width) -> Result<Width, String> {
    if !crate::valid_width(left) || !crate::valid_width(right) {
        return Err(format!("Invalid operand width for {op}"));
    }
    let common = left.max(right);
    let width = match op {
        "+" => common.checked_add(1),
        "*" => left.checked_add(right),
        "&" | "|" | "^" | "-" => Some(common),
        "/" | "%" | "divs" | "mods" | "<<" | ">>" | ">>>" => Some(left),
        "==" | "!=" | "<" | "<=" | ">" | ">=" | "slt" | "sle" | "sgt" | "sge" => Some(1),
        _ => return Err(format!("Unsupported FIRRTL binary operator {op:?}")),
    };
    width
        .filter(|w| crate::valid_width(*w))
        .ok_or_else(|| format!("Result width overflow for {op}"))
}

impl Module {
    /// Build a generator operation. Use [Expr::Binary] for an explicitly
    /// sized operation.
    pub fn infix(&mut self, op: &str, left: Id, right: Id) -> Result<Id, String> {
        self.check_id(left)?;
        self.check_id(right)?;
        let width = infix_width(op, self.exprs[left].width(), self.exprs[right].width())?;
        Ok(self.expr(Expr::Infix(width, op.into(), left, right)))
    }

    fn resized_operand(&mut self, id: Id, width: Width) -> Id {
        if self.exprs[id].width() == width {
            id
        } else {
            self.expr(Expr::Resize(width, id))
        }
    }

    // Run after validating the input DAG. Auxiliary nodes are private to
    // the builder and appended out of line to keep all public IDs stable.
    pub(crate) fn size_operands(&mut self) -> Result<(), String> {
        for i in 0..self.exprs.len() {
            let Expr::Infix(width, op, left, right) = &self.exprs[i] else {
                continue;
            };
            let (width, op, left, right) = (*width, op.clone(), *left, *right);
            let lhs = self.exprs[left].width();
            let rhs = self.exprs[right].width();
            let inferred = infix_width(&op, lhs, rhs)?;
            if width != inferred {
                return Err(format!(
                    "Invalid {} expression {i} ({op}): expected width {inferred}, got {width}",
                    self.name
                ));
            }
            // Signed operations interpret both bit patterns at the left
            // operand width. An unsigned divisor or count can be wider.
            let operand = match op.as_str() {
                "slt" | "sle" | "sgt" | "sge" | ">>>" | "divs" | "mods" => lhs,
                _ => lhs.max(rhs),
            };
            let a = self.resized_operand(left, operand);
            let b = self.resized_operand(right, operand);
            let bits = match op.as_str() {
                "/" | "%" | "<<" | ">>" => width.max(operand),
                _ => width,
            };
            let value = Expr::Binary(bits, op, a, b);
            self.exprs[i] = if width == bits {
                value
            } else {
                Expr::Resize(width, self.expr(value))
            };
        }
        Ok(())
    }
}
