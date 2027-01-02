//! RHDP v1. Serialize reachable expressions in operand-first order. Intern
//! values by type and operands, not by source location or signal alias.
use super::design::*;
use crate::RELEASE;
use circt_projection::{Direction, Expr, Id, Module, ResetKind, Statement};
use indexmap::IndexSet;
use num_bigint::BigUint;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write;

pub const PLAN_VERSION: u32 = 1;
const HEADER: usize = 76;
const MAX: usize = 512 * 1024 * 1024;

pub fn check_plan(bytes: &[u8]) -> Res<String> {
    if !bytes.starts_with(b"RHDP") {
        return Err("Invalid Rust plan".into());
    }
    if bytes.len() < HEADER {
        return Err("Truncated Rust plan".into());
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != PLAN_VERSION {
        return Err(format!("Unsupported Rust plan version {version}"));
    }
    let size = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if size > MAX || size != bytes.len() - HEADER {
        return Err("Invalid Rust plan size".into());
    }
    let checksum = Sha256::new()
        .chain_update(&bytes[..44])
        .chain_update(&bytes[HEADER..])
        .finalize();
    if checksum[..] != bytes[44..HEADER] {
        return Err("Corrupt Rust plan".into());
    }
    let mut key = String::with_capacity(64);
    for byte in &bytes[12..44] {
        write!(key, "{byte:02x}").unwrap();
    }
    Ok(key)
}

pub fn model_key(
    fingerprint: &str,
    top: &str,
    backend: &str,
    target: &str,
    abi: u32,
    options: &Map<String, Value>,
) -> Res<String> {
    let mut sorted = Value::Object(options.clone());
    sorted.sort_all_objects();
    let identity = (
        fingerprint,
        top,
        PROFILE,
        RELEASE,
        backend,
        target,
        abi,
        sorted,
    );
    Ok(digest(
        &serde_json::to_vec(&identity).map_err(|e| e.to_string())?,
    ))
}
impl Design {
    pub fn model_key(
        &self,
        backend: &str,
        target: &str,
        abi: u32,
        options: &Map<String, Value>,
    ) -> Res<String> {
        model_key(
            self.fingerprint(),
            self.top(),
            backend,
            target,
            abi,
            options,
        )
    }
    pub fn plan(&self, key: &str) -> Res<Vec<u8>> {
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid Rust plan model ID".into());
        }
        let mut model = self.flat("")?;
        lower_signed(&mut model)?;
        let mut bytes = Writer(Vec::from(&b"RHDP"[..]));
        bytes.word(PLAN_VERSION);
        bytes.word(0);
        for i in (0..64).step_by(2) {
            bytes
                .0
                .push(u8::from_str_radix(&key[i..i + 2], 16).unwrap());
        }
        bytes.0.resize(HEADER, 0);
        bytes.payload(&model)?;
        let size = bytes.0.len() - HEADER;
        if size > MAX {
            return Err("Rust plan exceeds maximum size".into());
        }
        bytes.0[8..12].copy_from_slice(&(size as u32).to_le_bytes());
        let sum = Sha256::new()
            .chain_update(&bytes.0[..44])
            .chain_update(&bytes.0[HEADER..])
            .finalize();
        bytes.0[44..HEADER].copy_from_slice(&sum);
        Ok(bytes.0)
    }
}

fn conditional_negate(model: &mut Module, bits: u32, data: Id, negative: Id) -> Id {
    let zero = model.expr(Expr::Literal(bits, "0".into()));
    let minus = model.expr(Expr::Binary(bits, "-".into(), zero, data));
    model.expr(Expr::Mux(bits, negative, minus, data))
}

// The runtime plan has only unsigned, width-bounded operations.
fn lower_signed(m: &mut Module) -> Res<()> {
    for i in 0..m.exprs.len() {
        let Expr::Binary(_, ref op, a, b) = m.exprs[i] else {
            continue;
        };
        let op = match op.as_str() {
            "slt" => "<",
            "sle" => "<=",
            "sgt" => ">",
            "sge" => ">=",
            "divs" => "/",
            "mods" => "%",
            ">>>" => ">>>",
            _ => continue,
        };
        let w = m.exprs[a].width();
        if w == 0 || w > 1 << 26 {
            return Err("Invalid signed operand width".into());
        }
        let value = match op {
            ">>>" => {
                let sign = m.expr(Expr::Slice(1, a, w - 1));
                let flipped = m.expr(Expr::Unary(w, "~".into(), a));
                let shift = m.expr(Expr::Binary(w, ">>".into(), flipped, b));
                let high = m.expr(Expr::Unary(w, "~".into(), shift));
                let low = m.expr(Expr::Binary(w, ">>".into(), a, b));
                Expr::Mux(w, sign, high, low)
            }
            "/" | "%" => {
                // Division truncates toward zero. Remainder follows the dividend.
                let sa = m.expr(Expr::Slice(1, a, w - 1));
                let sb = m.expr(Expr::Slice(1, b, w - 1));
                let x = conditional_negate(m, w, a, sa);
                let y = conditional_negate(m, w, b, sb);
                let mag = m.expr(Expr::Binary(w, op.into(), x, y));
                let sign = if op == "%" {
                    sa
                } else {
                    m.expr(Expr::Binary(1, "^".into(), sa, sb))
                };
                conditional_negate(m, w, mag, sign);
                m.exprs.pop().unwrap()
            }
            _ => {
                let bit = m.expr(Expr::Literal(
                    w,
                    (BigUint::from(1u8) << (w - 1)).to_string(),
                ));
                let x = m.expr(Expr::Binary(w, "^".into(), a, bit));
                let y = m.expr(Expr::Binary(w, "^".into(), b, bit));
                Expr::Binary(1, op.into(), x, y)
            }
        };
        m.exprs[i] = value;
    }
    Ok(())
}

#[derive(PartialEq, Eq, Hash)]
struct Record<'a> {
    tag: u32,
    width: u32,
    text: Option<&'a str>,
    offset: Option<u32>,
    args: Vec<u32>,
}
#[derive(Default)]
struct Arena<'a> {
    ids: HashMap<Id, u32>,
    records: IndexSet<Record<'a>>,
}
impl<'a> Arena<'a> {
    fn visit(&mut self, m: &'a Module, id: Id) -> Res<()> {
        use Expr::*;
        let mut queue = vec![(id, false)];
        while let Some((id, finish)) = queue.pop() {
            if self.ids.contains_key(&id) {
                continue;
            }
            let expr = &m.exprs[id];
            if !finish {
                queue.push((id, true));
                match expr {
                    Signal(..) | Literal(..) => (),
                    Unary(_, _, a) | Slice(_, a, _) | Resize(_, a) | MemoryRead(_, _, a) => {
                        queue.push((*a, false))
                    }
                    Binary(_, _, a, b) => queue.extend([(*b, false), (*a, false)]),
                    Mux(_, c, a, b) => queue.extend([(*b, false), (*a, false), (*c, false)]),
                    Concat(_, parts) => queue.extend(parts.iter().rev().map(|&i| (i, false))),
                    _ => return Err("Unsupported Rust plan expression".into()),
                }
                continue;
            }
            let r = |x: &Id| self.ids[x];
            let (tag, text, offset, args) = match expr {
                Signal(_, s) => (0, Some(s.as_str()), None, vec![]),
                Literal(_, s) => (1, Some(s.as_str()), None, vec![]),
                Unary(_, s, a) => (2, Some(s.as_str()), None, vec![r(a)]),
                Binary(_, s, a, b) => (3, Some(s.as_str()), None, vec![r(a), r(b)]),
                Mux(_, c, a, b) => (4, None, None, vec![r(c), r(a), r(b)]),
                Slice(_, x, lo) => (5, None, Some(*lo), vec![r(x)]),
                Concat(_, parts) => (6, None, None, parts.iter().map(r).collect()),
                Resize(_, x) => (7, None, None, vec![r(x)]),
                MemoryRead(_, s, a) => (8, Some(s.as_str()), None, vec![r(a)]),
                _ => return Err("Unsupported Rust plan expression".into()),
            };
            let (index, _) = self.records.insert_full(Record {
                tag,
                width: expr.width(),
                text,
                offset,
                args,
            });
            self.ids.insert(
                id,
                index
                    .try_into()
                    .map_err(|_| "Too many Rust plan expressions")?,
            );
        }
        Ok(())
    }
}
struct Writer(Vec<u8>);
impl Writer {
    fn word(&mut self, n: u32) {
        self.0.extend(n.to_le_bytes())
    }
    fn count(&mut self, n: usize) -> Res<()> {
        self.word(n.try_into().map_err(|_| "Invalid Rust plan length")?);
        Ok(())
    }
    fn text(&mut self, s: &str) -> Res<()> {
        self.count(s.len())?;
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
    fn signal(&mut self, name: &str, width: u32) -> Res<()> {
        self.text(name)?;
        self.word(width);
        Ok(())
    }
    fn payload(&mut self, m: &Module) -> Res<()> {
        self.text(&m.name)?;
        self.count(m.ports.len())?;
        for p in &m.ports {
            self.signal(&p.name, p.width)?;
            self.word(u32::from(p.direction == Direction::Out));
        }
        self.count(m.nets.len())?;
        for n in &m.nets {
            self.signal(&n.name, n.width)?;
        }
        let mut arena = Arena::default();
        for a in &m.assigns {
            arena.visit(m, a.expr)?;
        }
        let mut states = Vec::new();
        let mut resets = HashMap::new();
        for p in &m.processes {
            for s in &p.statements {
                let Statement::Assign(a) = s else {
                    return Err("Expected a single register assignment".into());
                };
                arena.visit(m, a.expr)?;
                if let Some(value) = p.reset_values.get(&a.target) {
                    resets.insert(&a.target, value.as_str());
                }
                states.push((p, a));
            }
        }
        self.count(m.regs.len())?;
        for r in &m.regs {
            self.signal(&r.name, r.width)?;
            self.text(
                r.preset
                    .as_deref()
                    .or_else(|| resets.get(&r.name).copied())
                    .unwrap_or("0"),
            )?;
        }
        for w in &m.write_ports {
            for id in [w.addr, w.data, w.enable] {
                arena.visit(m, id)?;
            }
        }
        self.count(arena.records.len())?;
        for r in arena.records {
            self.word(r.tag);
            self.word(r.width);
            if let Some(text) = r.text {
                self.text(text)?;
            }
            if r.tag == 6 {
                self.count(r.args.len())?;
            }
            for arg in r.args {
                self.word(arg)
            }
            if let Some(offset) = r.offset {
                self.word(offset);
            }
        }
        self.count(m.assigns.len())?;
        for a in &m.assigns {
            self.text(&a.target)?;
            self.word(arena.ids[&a.expr]);
        }
        self.count(states.len())?;
        for (p, a) in states {
            self.text(&a.target)?;
            self.text(p.clock.as_deref().ok_or("Missing register clock")?)?;
            self.word(arena.ids[&a.expr]);
            if let Some(reset) = p
                .reset
                .as_ref()
                .filter(|_| p.reset_kind == ResetKind::Async)
            {
                self.word(if p.reset_active_low { 2 } else { 1 });
                self.text(reset)?;
                self.text(&p.reset_values[&a.target])?;
            } else {
                self.word(0);
            }
        }
        self.count(m.memories.len())?;
        for mem in &m.memories {
            self.signal(&mem.name, mem.width)?;
            self.count(mem.depth)?;
            self.count(mem.initial_data.len())?;
            for word in &mem.initial_data {
                self.text(word)?;
            }
        }
        self.count(m.write_ports.len())?;
        for p in &m.write_ports {
            self.text(&p.memory)?;
            self.text(&p.clock)?;
            for id in [p.addr, p.data, p.enable] {
                self.word(arena.ids[&id]);
            }
        }
        Ok(())
    }
}
