//! A compact, interned two-state value graph. Widths can be fixed, defer to
//! a parameter, or take the maximum of several elaboration-time terms.
use super::*;
use num_traits::{One, ToPrimitive, Zero};
use std::{collections::BTreeSet, rc::Rc};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum Width {
    Fixed(usize),
    Param(String),
    Max(Vec<Width>),
}

impl Width {
    pub fn fixed(&self) -> Result<usize> {
        match self {
            Self::Fixed(n) => Ok(*n),
            _ => Err("Expected a fixed bit width".into()),
        }
    }
    pub fn common(a: &Self, b: &Self) -> Self {
        let mut names = BTreeSet::new();
        let mut bits = 1;
        let mut stack = vec![a, b];
        while let Some(w) = stack.pop() {
            match w {
                Self::Fixed(n) => bits = bits.max(*n),
                Self::Param(name) => {
                    names.insert(name);
                }
                Self::Max(terms) => stack.extend(terms),
            }
        }
        if names.is_empty() {
            return Self::Fixed(bits);
        }
        let mut terms: Vec<_> = names.into_iter().cloned().map(Self::Param).collect();
        if bits > 1 {
            terms.push(Self::Fixed(bits))
        }
        if terms.len() == 1 {
            terms.remove(0)
        } else {
            Self::Max(terms)
        }
    }
}

impl From<usize> for Width {
    fn from(n: usize) -> Self {
        Self::Fixed(n)
    }
}

pub const BIT: Width = Width::Fixed(1);
pub type Id = usize;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Expr {
    pub op: &'static str,
    pub width: Width,
    pub args: Vec<Value>,
}

impl Expr {
    pub fn arg(&self, i: usize) -> Id {
        index(&self.args[i])
    }
    pub fn name(&self) -> &str {
        self.args[0].as_str().unwrap_or("")
    }
    pub fn as_json(&self) -> Value {
        Value::Array(
            [json!(self.op), json!(self.width)]
                .into_iter()
                .chain(self.args.iter().cloned())
                .collect(),
        )
    }
}

pub fn mask(bits: usize) -> BigInt {
    (BigInt::one() << bits) - 1u8
}
pub fn bit_length(n: usize) -> usize {
    (usize::BITS - n.leading_zeros()) as usize
}

#[derive(Default)]
pub struct Graph {
    pub nodes: Vec<Rc<Expr>>,
    lookup: HashMap<Rc<Expr>, Id>,
}

impl Graph {
    pub fn add(&mut self, op: &'static str, width: impl Into<Width>, args: Vec<Value>) -> Id {
        let expr = Expr {
            op,
            width: width.into(),
            args,
        };
        if let Some(id) = self.lookup.get(&expr) {
            return *id;
        }
        let expr = Rc::new(expr);
        let index = self.nodes.len();
        self.lookup.insert(expr.clone(), index);
        self.nodes.push(expr);
        index
    }

    pub fn width(&self, v: Id) -> Width {
        self.nodes[v].width.clone()
    }
    pub fn bits(&self, v: Id) -> Result<usize> {
        self.nodes[v].width.fixed()
    }

    pub fn literal(&mut self, n: impl Into<BigInt>, width: impl Into<Width>) -> Id {
        let width = width.into();
        let mut value = n.into();
        if let Width::Fixed(bits) = width {
            value &= mask(bits)
        }
        self.add("literal", width, vec![integer(&value)])
    }

    pub fn number(&self, v: Id) -> Option<BigInt> {
        let node = &self.nodes[v];
        if node.op == "literal" && matches!(node.width, Width::Fixed(_)) {
            node.args[0].to_string().parse().ok()
        } else {
            None
        }
    }

    pub fn resize(&mut self, v: Id, width: impl Into<Width>, signed: bool) -> Id {
        let width = width.into();
        let from = self.width(v);
        if from == width {
            return v;
        }
        if let (Some(mut n), Width::Fixed(bits), Width::Fixed(_)) = (self.number(v), from, &width) {
            if signed && bits != 0 && n.bit((bits - 1) as u64) {
                n -= BigInt::one() << bits
            }
            return self.literal(n, width);
        }
        self.add(
            if signed { "signed_resize" } else { "resize" },
            width,
            vec![json!(v)],
        )
    }

    pub fn binary(&mut self, op: &'static str, width: impl Into<Width>, left: Id, right: Id) -> Id {
        let width = width.into();
        let a = self.number(left);
        let b = self.number(right);
        if let (Some(x), Some(y)) = (&a, &b) {
            let bits = self.bits(left).unwrap_or_default();
            let boolean = |flag| Some(BigInt::from(u8::from(flag)));
            let fold = match op {
                "+" => Some(x + y),
                "-" => Some(x - y),
                "*" => Some(x * y),
                "/" if !y.is_zero() => Some(x / y),
                "%" if !y.is_zero() => Some(x % y),
                "divs" | "mods" if bits > 0 && !y.is_zero() && self.bits(right) == Ok(bits) => {
                    // Slang has sized both operands. Interpret the bit patterns
                    // as signed before BigInt division truncates toward zero.
                    let sign = BigInt::one() << (bits - 1);
                    let x = (x ^ &sign) - &sign;
                    let y = (y ^ &sign) - &sign;
                    Some(if op == "divs" { x / y } else { x % y })
                }
                "&" => Some(x & y),
                "|" => Some(x | y),
                "^" => Some(x ^ y),
                "<" => boolean(x < y),
                ">" => boolean(x > y),
                "ule" => boolean(x <= y),
                "uge" => boolean(x >= y),
                "==" => boolean(x == y),
                "!=" => boolean(x != y),
                "slt" | "sgt" | "sle" | "sge" if bits > 0 => {
                    let sign = BigInt::one() << (bits - 1);
                    let x = x ^ &sign;
                    let y = y ^ &sign;
                    boolean(match op {
                        "slt" => x < y,
                        "sgt" => x > y,
                        "sle" => x <= y,
                        _ => x >= y,
                    })
                }
                "<<" | ">>" => {
                    let shift = y.to_usize().unwrap_or(bits);
                    Some(if shift >= bits {
                        BigInt::zero()
                    } else if op == "<<" {
                        x << shift
                    } else {
                        x >> shift
                    })
                }
                _ => None,
            };
            if let Some(n) = fold {
                return self.literal(n, width);
            }
        }
        if matches!(op, "&" | "|") && width == BIT {
            if let Some(n) = a {
                return if n.is_zero() == (op == "|") {
                    right
                } else {
                    left
                };
            }
            if let Some(n) = b {
                return if n.is_zero() == (op == "|") {
                    left
                } else {
                    right
                };
            }
        }
        self.add(op, width, vec![json!(left), json!(right)])
    }

    pub fn negate(&mut self, v: Id) -> Id {
        if self.nodes[v].op == "~" {
            return self.nodes[v].arg(0);
        }
        if let Some(n) = self.number(v) {
            return self.literal(!n, self.width(v));
        }
        self.add("~", self.width(v), vec![json!(v)])
    }

    pub fn truth(&mut self, v: Id) -> Id {
        if self.width(v) == BIT {
            return v;
        }
        if let Some(n) = self.number(v) {
            return self.literal(u8::from(!n.is_zero()), 1);
        }
        self.add("or", 1, vec![json!(v)])
    }

    pub fn mux(&mut self, test: Id, yes: Id, no: Id) -> Id {
        if yes == no {
            return yes;
        }
        if let Some(n) = self.number(test) {
            return if n.is_zero() { no } else { yes };
        }
        if self.width(yes) == BIT && self.width(no) == BIT {
            if let (Some(a), Some(b)) = (self.number(yes), self.number(no)) {
                if a.is_one() && b.is_zero() {
                    return test;
                }
                if a.is_zero() && b.is_one() {
                    return self.negate(test);
                }
            }
        }
        self.add(
            "mux",
            self.width(yes),
            vec![json!(test), json!(yes), json!(no)],
        )
    }

    pub fn part(&mut self, v: Id, low: usize, width: usize) -> Result<Id> {
        let bits = self.width(v);
        if low == 0 && bits == Width::Fixed(width) {
            return Ok(v);
        }
        let end = low.checked_add(width).ok_or("Bit selection overflow")?;
        if let Width::Fixed(n) = bits {
            if end > n {
                return Err(format!(
                    "Out-of-range selection [{}:{low}] of {n}-bit signal",
                    end.saturating_sub(1)
                ));
            }
        }
        if let Some(n) = self.number(v) {
            return Ok(self.literal(n >> low, width));
        }
        let node = &self.nodes[v];
        if node.op == "part" {
            return self.part(node.arg(0), node.arg(1) + low, width);
        }
        Ok(self.add("part", width, vec![json!(v), json!(low)]))
    }

    pub fn cat(&mut self, items: &[Id]) -> Result<Id> {
        if let [single] = items {
            return Ok(*single);
        }
        let mut bits = 0;
        let mut value = Some(BigInt::zero());
        for &id in items {
            let n = self.bits(id)?;
            bits += n;
            if let Some(previous) = value {
                value = self.number(id).map(|v| (previous << n) | v)
            }
        }
        if let Some(v) = value {
            return Ok(self.literal(v, bits));
        }
        Ok(self.add("cat", bits, items.iter().map(|v| json!(v)).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integral_division_keeps_width_and_rounds_toward_zero() {
        let mut g = Graph::default();
        let positive: BigInt = (BigInt::one() << 175usize) + 7;
        let sign = BigInt::one() << 192usize;
        for (x, y) in [(-13, 4), (13, -4), (-13, -4), (13, 4)] {
            let a = g.literal(x, 193);
            let b = g.literal(y, 193);
            for (op, value) in [("divs", x / y), ("mods", x % y)] {
                let result = g.binary(op, 193, a, b);
                assert_eq!(g.number(result), Some(BigInt::from(value) & mask(193)));
            }
        }
        let large = g.literal(&sign + &positive, 193);
        let small = g.literal(3, 193);
        for (op, value) in [
            ("/", (&sign + &positive) / 3),
            ("%", (&sign + &positive) % 3),
        ] {
            let result = g.binary(op, 193, large, small);
            assert_eq!(g.number(result), Some(value));
        }
        let min = g.literal(sign.clone(), 193);
        let minus_one = g.literal(-1, 193);
        let result = g.binary("divs", 193, min, minus_one);
        assert_eq!(g.number(result), Some(sign));
        let zero = g.literal(0, 193);
        for op in ["/", "%", "divs", "mods"] {
            let result = g.binary(op, 193, large, zero);
            assert!(g.number(result).is_none());
        }
    }
}
