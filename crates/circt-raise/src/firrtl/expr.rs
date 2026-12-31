//! Width-exact scalar operations recovered from FIRRTL. The expression
//! arena is a DAG; the emitter never needs to infer widths or signedness.
use crate::{
    source::{Operation, Type},
    Result,
};
use indexmap::IndexSet;
use num_bigint::BigInt;
use num_traits::{One, Zero};
use serde::Serialize;
use std::rc::Rc;

pub type Id = usize;
pub type Val = Rc<Signal>;

pub struct Signal {
    pub ty: Type,
    pub name: Option<String>,
    pub children: Option<Vec<Val>>,
    pub number: Option<BigInt>,
    pub id: Option<Id>,
}

impl Signal {
    pub fn new(ty: &Type, id: Option<Id>) -> Self {
        Self {
            ty: ty.clone(),
            name: None,
            children: None,
            number: None,
            id,
        }
    }

    pub fn expr(&self) -> Result<Id> {
        if self.children.is_some() {
            return Err(format!("Expected a scalar, got {}", self.ty.spelling));
        }
        self.id
            .ok_or_else(|| "FIRRTL invalid value affects observable logic".into())
    }

    pub fn key(&self) -> Result<&str> {
        self.name
            .as_deref()
            .ok_or_else(|| "Dynamic FIRRTL write target is unsupported".into())
    }

    pub fn width(&self) -> Result<usize> {
        width(&self.ty)
    }

    fn signed(&self) -> bool {
        self.ty.kind == "sint"
    }

    fn integer(&self, number: &BigInt) -> Result<BigInt> {
        let bits = self.width()?;
        if self.signed() && bits > 0 && number.bit((bits - 1) as u64) {
            Ok(number - (BigInt::one() << bits))
        } else {
            Ok(number.clone())
        }
    }

    pub fn parts(&self) -> Result<&[Val]> {
        self.children
            .as_deref()
            .ok_or_else(|| format!("Expected an aggregate, got {}", self.ty.spelling))
    }
}

fn width(ty: &Type) -> Result<usize> {
    ty.width
        .ok_or_else(|| format!("Unresolved width for FIRRTL type {}", ty.spelling))
}

#[derive(Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Expr {
    Signal(String),
    Literal(String, usize),
    Slice(Id, usize, usize),
    Repeat(Id, usize),
    MemoryRead(String, Id, usize),
    Unary(&'static str, Id),
    Binary(&'static str, Id, Id),
    Mux(Id, Id, Id),
}

#[derive(Default)]
pub struct Graph {
    pub nodes: IndexSet<Expr>,
    costs: Vec<usize>,
}

pub fn operand(args: &[Val], index: usize) -> Result<&Val> {
    args.get(index)
        .ok_or_else(|| format!("Missing FIRRTL operand {index}"))
}

impl Graph {
    pub fn cost(&self, id: Id) -> usize {
        self.costs[id]
    }

    // A bounded estimate of printed expression size keeps long priority
    // cascades shared while allowing short Chisel temporaries to disappear.
    pub fn add(&mut self, expr: Expr) -> Id {
        use Expr::*;
        let (id, new) = self.nodes.insert_full(expr);
        if new {
            let digits = |n: &usize| n.to_string().len();
            let cost = match &self.nodes[id] {
                Signal(name) => {
                    name.len()
                        + if name.starts_with(|c: char| c.is_ascii_uppercase()) {
                            12
                        } else {
                            0
                        }
                }
                Literal(n, bits) => 14 + n.len() + digits(bits),
                Slice(x, hi, lo) => {
                    self.cost(*x) + 2 + digits(hi) + if hi == lo { 0 } else { 2 + digits(lo) }
                }
                Repeat(x, count) => self.cost(*x) + 12 + digits(count),
                MemoryRead(name, addr, bits) => self.cost(*addr) + name.len() + digits(bits) + 27,
                Unary(k, x) => {
                    self.cost(*x)
                        + match *k {
                            "not" => 3,
                            "orr" => 11,
                            _ => 12,
                        }
                }
                Binary(k, x, y) => {
                    self.cost(*x)
                        + self.cost(*y)
                        + match *k {
                            "cat" | "shrs" | "divs" | "mods" => 7,
                            "eq" | "neq" | "shl" | "shr" | "slt" | "sle" | "sgt" | "sge"
                            | "ule" | "uge" => 6,
                            _ => 5,
                        }
                }
                Mux(c, x, y) => self.cost(*c) + self.cost(*x) + self.cost(*y) + 9,
            };
            self.costs.push(cost.min(1024));
        }
        id
    }

    fn bits(number: BigInt, bits: usize) -> BigInt {
        number & ((BigInt::one() << bits) - 1u8)
    }

    fn literal(&mut self, ty: &Type, number: BigInt) -> Result<Val> {
        let bits = width(ty)?;
        let n = Self::bits(number, bits);
        let id = self.add(Expr::Literal(n.to_string(), bits));
        Ok(Rc::new(Signal {
            number: Some(n),
            ..Signal::new(ty, Some(id))
        }))
    }

    fn resize(&mut self, value: &Signal, bits: usize) -> Result<Id> {
        let from = value.width()?;
        if bits == from {
            return value.expr();
        }
        if let Some(number) = &value.number {
            let n = Self::bits(value.integer(number)?, bits);
            return Ok(self.add(Expr::Literal(n.to_string(), bits)));
        }
        let x = value.expr()?;
        if bits < from {
            let high = bits.checked_sub(1).ok_or("Empty FIRRTL slice")?;
            return Ok(self.add(Expr::Slice(x, high, 0)));
        }
        let extension = bits - from;
        let high = if value.signed() {
            let sign = from.checked_sub(1).ok_or("Empty signed FIRRTL vector")?;
            let bit = self.add(Expr::Slice(x, sign, sign));
            self.add(Expr::Repeat(bit, extension))
        } else {
            self.add(Expr::Literal("0".into(), extension))
        };
        Ok(self.add(Expr::Binary("cat", high, x)))
    }

    pub fn fit(&mut self, value: &Val, target: &Type) -> Result<Val> {
        if &value.ty == target {
            return Ok(Rc::clone(value));
        }
        if let Some(number) = &value.number {
            return self.literal(target, value.integer(number)?);
        }
        Ok(Rc::new(Signal::new(
            target,
            Some(self.resize(value, width(target)?)?),
        )))
    }

    pub fn select(&mut self, condition: &Val, yes: &Val, no: &Val, ty: &Type) -> Result<Val> {
        if let Some(xs) = &yes.children {
            let ys = no.parts()?;
            let mut parts = vec![];
            for (i, x) in xs.iter().enumerate() {
                let child = ty
                    .element
                    .as_deref()
                    .or_else(|| ty.fields.as_ref()?.get(i).map(|f| &f.type_info))
                    .ok_or("Missing FIRRTL aggregate member")?;
                parts.push(self.select(condition, x, operand(ys, i)?, child)?);
            }
            return Ok(Rc::new(Signal {
                children: Some(parts),
                ..Signal::new(ty, None)
            }));
        }
        if yes.expr()? == no.expr()? {
            return self.fit(yes, ty);
        }
        let bits = width(ty)?;
        if bits == 1
            && yes.number.as_ref().is_some_and(One::is_one)
            && no.number.as_ref().is_some_and(Zero::is_zero)
        {
            return self.fit(condition, ty);
        }
        let x = self.resize(yes, bits)?;
        let y = self.resize(no, bits)?;
        let id = self.add(Expr::Mux(condition.expr()?, x, y));
        Ok(Rc::new(Signal::new(ty, Some(id))))
    }

    // Dynamic FIRRTL vector selection ignores the high bits of the index.
    // A balanced tree avoids linear mux depth.
    fn indexed(&mut self, elements: &[Val], index: &Val, ty: &Type) -> Result<Val> {
        if elements.is_empty() {
            return Err("Empty FIRRTL vector".into());
        }
        if !elements.len().is_power_of_two() {
            return Err("Dynamic indexing requires a power-of-two vector".into());
        }
        if elements.len() == 1 {
            return Ok(elements[0].clone());
        }
        let mid = elements.len() / 2;
        let bit = mid.ilog2() as usize;
        let lo = self.indexed(&elements[..mid], index, ty)?;
        if bit >= index.width()? {
            return Ok(lo);
        }
        let hi = self.indexed(&elements[mid..], index, ty)?;
        let c = self.add(Expr::Slice(index.expr()?, bit, bit));
        let cond = Rc::new(Signal::new(
            &Type {
                kind: "uint".into(),
                width: Some(1),
                ..Default::default()
            },
            Some(c),
        ));
        self.select(&cond, &hi, &lo, ty)
    }

    fn binary(&mut self, kind: &'static str, a: &Signal, b: &Signal, bits: usize) -> Result<Id> {
        let x = self.resize(a, bits)?;
        let y = self.resize(b, bits)?;
        Ok(self.add(Expr::Binary(kind, x, y)))
    }

    pub fn operation(&mut self, op: &Operation, kind: &str, args: &[Val]) -> Result<Val> {
        let ty = &op
            .results
            .first()
            .ok_or_else(|| format!("Unsupported FIRRTL statement {kind}"))?
            .type_info;
        if kind == "invalidvalue" {
            return Ok(Rc::new(Signal::new(ty, None)));
        }
        if kind == "mux" {
            return self.select(operand(args, 0)?, operand(args, 1)?, operand(args, 2)?, ty);
        }
        if kind == "subaccess" {
            return self.indexed(operand(args, 0)?.parts()?, operand(args, 1)?, ty);
        }
        let bits = width(ty)?;
        if bits == 0 && matches!(kind, "shr" | "head" | "tail") {
            return self.literal(ty, BigInt::zero());
        }
        if kind == "constant" {
            let number = op
                .attributes
                .get("value")
                .ok_or("Missing FIRRTL literal")?
                .to_string();
            return self.literal(ty, number.parse().map_err(|_| "Invalid FIRRTL integer")?);
        }
        let a = operand(args, 0)?;
        let b = || operand(args, 1);
        let high = || bits.checked_sub(1).ok_or("Empty FIRRTL result");
        let last = || {
            a.width()?
                .checked_sub(1)
                .ok_or_else(|| "Empty FIRRTL operand".to_owned())
        };
        let shift = || op.index("amount");
        let id = match kind {
            "asUInt" | "asSInt" | "asClock" | "asAsyncReset" | "constCast" | "cvt" | "pad" => {
                self.resize(a, bits)?
            }
            "bits" => self.add(Expr::Slice(a.expr()?, op.index("hi")?, op.index("lo")?)),
            "head" => self.add(Expr::Slice(
                a.expr()?,
                last()?,
                a.width()?
                    .checked_sub(shift()?)
                    .ok_or("Invalid FIRRTL head")?,
            )),
            "tail" => self.add(Expr::Slice(a.expr()?, high()?, 0)),
            "cat" => self.add(Expr::Binary("cat", a.expr()?, b()?.expr()?)),
            "neg" => {
                let zero = self.add(Expr::Literal("0".into(), bits));
                let x = self.resize(a, bits)?;
                self.add(Expr::Binary("sub", zero, x))
            }
            "not" | "andr" | "orr" | "xorr" => {
                let name = match kind {
                    "not" => "not",
                    "andr" => "andr",
                    "orr" => "orr",
                    _ => "xorr",
                };
                self.add(Expr::Unary(name, a.expr()?))
            }
            "lt" | "leq" | "gt" | "geq" | "eq" | "neq" => {
                let name = match (kind, a.signed()) {
                    ("lt", true) => "slt",
                    ("lt", false) => "lt",
                    ("gt", true) => "sgt",
                    ("gt", false) => "gt",
                    ("leq", true) => "sle",
                    ("leq", false) => "ule",
                    ("geq", true) => "sge",
                    ("geq", false) => "uge",
                    ("eq", _) => "eq",
                    _ => "neq",
                };
                self.binary(name, a, b()?, a.width()?.max(b()?.width()?))?
            }
            "and" | "or" | "xor" | "sub" => {
                let name = match kind {
                    "and" => "and",
                    "or" => "or",
                    "xor" => "xor",
                    _ => "sub",
                };
                self.binary(name, a, b()?, bits)?
            }
            "add" => {
                // Carry-growing addition must extend both signed operands first.
                let input = if a.signed() { bits } else { high()? };
                let sum = self.binary("add", a, b()?, input)?;
                if a.signed() {
                    self.add(Expr::Slice(sum, high()?, 0))
                } else {
                    sum
                }
            }
            "mul" => {
                let product = self.binary("mul", a, b()?, bits)?;
                self.add(Expr::Slice(product, high()?, 0))
            }
            "div" | "rem" => {
                let name = match (kind, a.signed()) {
                    ("div", true) => "divs",
                    ("div", false) => "div",
                    (_, true) => "mods",
                    _ => "mod",
                };
                let input = bits.max(a.width()?).max(b()?.width()?);
                let quotient = self.binary(name, a, b()?, input)?;
                if bits == input {
                    quotient
                } else {
                    self.add(Expr::Slice(quotient, high()?, 0))
                }
            }
            "shl" => {
                let amount = shift()?;
                if amount == 0 {
                    a.expr()?
                } else {
                    let zero = self.add(Expr::Literal("0".into(), amount));
                    self.add(Expr::Binary("cat", a.expr()?, zero))
                }
            }
            "shr" => self.add(Expr::Slice(a.expr()?, last()?, shift()?.min(last()?))),
            "dshl" | "dshlw" => {
                let x = self.resize(a, bits)?;
                self.add(Expr::Binary("shl", x, b()?.expr()?))
            }
            "dshr" => self.add(Expr::Binary(
                if a.signed() { "shrs" } else { "shr" },
                a.expr()?,
                b()?.expr()?,
            )),
            _ => return Err(format!("Unsupported FIRRTL primitive {kind}")),
        };
        Ok(Rc::new(Signal::new(ty, Some(id))))
    }
}
