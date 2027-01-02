//! Keep functional aggregate updates in a DAG. Reading takes the value before
//! the clock edge. Writing visits base-to-result order and merges path enables.
use super::*;
use circt_projection::{Memory, Write};
use indexmap::IndexSet;
use num_bigint::BigInt;
use std::sync::Arc;

#[derive(Clone)]
pub(super) enum Array {
    Memory(usize),
    Words(Arc<[Id]>),
    Inject {
        base: usize,
        index: Id,
        data: Id,
        enable: Option<Id>,
    },
    Choice {
        select: Id,
        yes: usize,
        no: usize,
    },
}
use Array::{Choice, Inject, Words};

fn address_width(depth: usize) -> u32 {
    (usize::BITS - depth.saturating_sub(1).leading_zeros()).max(1)
}
fn expanded(depth: usize) -> Res<usize> {
    if depth > 1 << 24 {
        return Err("Expanded memory exceeds the maximum image size".into());
    }
    Ok(depth)
}
fn unpack(value: BigInt, out: &ResultInfo) -> Res<Vec<String>> {
    let depth = expanded(out.depth as usize)?;
    let width = out.element_width;
    if width == 0 || width > 1 << 24 {
        return Err("Invalid array element width".into());
    }
    let raw = value.to_signed_bytes_le();
    let sign = if value.sign() == num_bigint::Sign::Minus {
        255
    } else {
        0
    };
    let mask = (BigInt::from(1) << width) - 1u8;
    let mut words = Vec::with_capacity(depth);
    for i in 0..depth {
        let bit = i * width as usize;
        let from = bit / 8;
        let until = (bit + width as usize).div_ceil(8);
        let slice = (from..until)
            .map(|j| raw.get(j).copied().unwrap_or(sign))
            .collect::<Vec<_>>();
        let word = (BigInt::from_bytes_le(num_bigint::Sign::Plus, &slice) >> (bit % 8)) & &mask;
        words.push(word.to_string());
    }
    Ok(words)
}

impl<'a> Frame<'a> {
    fn array(&mut self, value: Array) -> usize {
        let i = self.here.arrays.len();
        self.here.arrays.push(value);
        i
    }
    fn one(&mut self) -> Id {
        if let Some(id) = self.one {
            return id;
        }
        let id = self.literal(1, 1);
        self.one = Some(id);
        id
    }
    fn gate(&mut self, a: Id, b: Id) -> Id {
        if self.one() == a {
            b
        } else {
            self.model.expr(Expr::Binary(1, "&".into(), a, b))
        }
    }
    fn memory(&mut self, i: usize, op: &Operation, initial_data: Vec<String>) -> Res<usize> {
        let r = op.output()?;
        if r.element_width == 0 {
            return Err(self.unsupported(op, "expected a one-dimensional integer memory"));
        }
        let name = self.storage(i, format!("mem_{}", r.id));
        let j = self.model.memories.len();
        self.model.memories.push(Memory {
            name,
            width: r.element_width,
            depth: r.depth as usize,
            initial_data,
        });
        Ok(self.array(Array::Memory(j)))
    }
    fn storage_for(&self, index: usize) -> Res<usize> {
        if let Array::Memory(i) = self.here.arrays[index] {
            Ok(i)
        } else {
            Err("Expected memory storage".into())
        }
    }
    pub(super) fn declare_firmem(&mut self, i: usize, op: &Operation) -> Res<()> {
        let read = op.number("readLatency")?;
        let write = op.number("writeLatency")?;
        let ruw = op.number("ruw")?;
        if read > 1 || write != 1 || ruw > 1 {
            return Err(self.unsupported(
                op,
                &format!("unsupported read/write timing {read}/{write} ruw={ruw}"),
            ));
        }
        if op.attributes.contains_key("init") {
            return Err(self.unsupported(op, "unbound memory initializer"));
        }
        let id = op.output()?.id;
        self.here.read_latencies.insert(id, read);
        let array = self.memory(i, op, Vec::new())?;
        self.here.bind(id, Data::Array(array));
        Ok(())
    }
    pub(super) fn declare_array(&mut self, i: usize, op: &Operation) -> Res<()> {
        let out = op.output()?;
        let words = if let Ok(raw) = op.attribute("preset") {
            unpack(integer(raw, 0)?, out)?
        } else {
            Vec::new()
        };
        let array = self.memory(i, op, words)?;
        self.here.bind(out.id, Data::Array(array));
        Ok(())
    }
    pub(super) fn firmem_write(&mut self, op: &Operation) -> Res<()> {
        let ids = &op.operands;
        let masked = op
            .attributes
            .get("operandSegmentSizes")
            .and_then(Value::as_array)
            .map(|a| a.last() == Some(&Value::from(1)))
            .unwrap_or(ids.len() > 5);
        if masked {
            return Err(self.unsupported(op, "masked writes"));
        }
        if !matches!(ids.len(), 4 | 5) {
            return Err(self.unsupported(op, "invalid write operands"));
        }
        let array = self.value(ids[0])?.array()?;
        let m = self.storage_for(array)?;
        let addr = self.bit(ids[1])?;
        let clk = self.bit(ids[2])?;
        let enable = if ids.len() == 5 {
            self.bit(ids[3])?
        } else {
            self.one()
        };
        let clock = self.materialize(clk, &format!("{}_clock", self.model.memories[m].name));
        let data = self.bit(*ids.last().unwrap())?;
        self.write(m, &clock, addr, data, enable);
        Ok(())
    }
    pub(super) fn firmem_read(&mut self, op: &Operation, args: &[Data]) -> Res<Id> {
        let id = op.output()?.id;
        let array = args[0].array()?;
        let mem = self.storage_for(array)?;
        let width = self.model.memories[mem].width;
        let read = self.read_word(array, args[1].bit()?)?;
        let enable = args.get(3).copied().map(Data::bit).transpose()?;
        if self.here.read_latencies[&op.operands[0]] == 0 {
            return Ok(if let Some(e) = enable {
                let zero = self.literal(0, width);
                self.mux(e, read, zero)
            } else {
                read
            });
        }
        let target = self.here.get(id)?.bit()?;
        let clock = self.materialize(
            args[2].bit()?,
            &format!("{}_clock", self.model.memories[mem].name),
        );
        let data = if let Some(e) = enable {
            self.mux(e, read, target)
        } else {
            read
        };
        let process = Process {
            clock: Some(clock),
            ..Process::default()
        };
        self.state(process, self.name(target)?, width, Some("0".into()), data);
        Ok(target)
    }
    pub(super) fn array_expression(
        &mut self,
        i: usize,
        op: &Operation,
        args: &[Data],
    ) -> Res<Data> {
        let out = op.output()?;
        let depth = out.depth as usize;
        let width = out.element_width;
        let array = match op.name.as_str() {
            "hw.wire" => args[0].array()?,
            "hw.aggregate_constant" => {
                let fields = op
                    .attributes
                    .get("fields")
                    .and_then(Value::as_array)
                    .filter(|a| a.len() == depth)
                    .ok_or_else(|| self.unsupported(op, "invalid array constant"))?;
                let words = fields
                    .iter()
                    .rev()
                    .map(|v| {
                        integer(v.as_str().ok_or("Missing array word")?, width)
                            .map(|n| n.to_string())
                    })
                    .collect::<Res<Vec<_>>>()?;
                if depth <= 512 && !self.here.scope.storage.contains_key(&i) {
                    let values = words.into_iter().map(|n| self.literal(n, width)).collect();
                    self.array(Words(values))
                } else {
                    self.memory(i, op, words)?
                }
            }
            "hw.array_create" => self.array(Words(
                args.iter().rev().map(|a| a.bit()).collect::<Res<_>>()?,
            )),
            "hw.array_slice" => {
                let array = args[0].array()?;
                let base = args[1].bit()?;
                let bits = self.width(base);
                let start = if let Expr::Literal(_, n) = &self.model.exprs[base] {
                    let begin = n.parse::<usize>().unwrap_or(usize::MAX);
                    if begin.saturating_add(depth) > self.depth(array) {
                        return Err(self.unsupported(op, "array slice outside source"));
                    }
                    Some(begin)
                } else {
                    None
                };
                let mut words = Vec::with_capacity(expanded(depth)?);
                for j in 0..depth {
                    let addr = if let Some(begin) = start {
                        self.literal(begin + j, bits)
                    } else if j == 0 {
                        base
                    } else {
                        let index = self.literal(j, bits);
                        self.model.expr(Expr::Binary(bits, "+".into(), base, index))
                    };
                    words.push(self.read_word(array, addr)?);
                }
                self.array(Words(words.into()))
            }
            "hw.array_concat" => {
                let mut words = Vec::with_capacity(expanded(depth)?);
                for arg in args.iter().rev() {
                    words.extend(self.words(arg.array()?)?);
                }
                self.array(Words(words.into()))
            }
            "hw.array_inject" => self.array(Inject {
                base: args[0].array()?,
                index: args[1].bit()?,
                data: args[2].bit()?,
                enable: args.get(3).copied().map(Data::bit).transpose()?,
            }),
            "comb.mux" => self.choice(args[0].bit()?, args[1].array()?, args[2].array()?),
            "hw.bitcast" => {
                let bits = args[0]
                    .bit()
                    .map_err(|_| self.unsupported(op, "non-integer bitcast"))?;
                if let Expr::Literal(_, n) = &self.model.exprs[bits] {
                    self.memory(i, op, unpack(integer(n, 0)?, out)?)?
                } else {
                    if width == 0 {
                        return Err(self.unsupported(op, "non-integer bitcast"));
                    }
                    let words = (0..expanded(depth)?)
                        .map(|j| {
                            self.model
                                .expr(Expr::Slice(width, bits, (j as u32) * width))
                        })
                        .collect();
                    self.array(Words(words))
                }
            }
            _ => return Err(self.unsupported(op, "unsupported operation")),
        };
        Ok(Data::Array(array))
    }
    fn choice(&mut self, select: Id, yes: usize, no: usize) -> usize {
        if yes == no {
            return yes;
        }
        for (arm, other, invert) in [(yes, no, false), (no, yes, true)] {
            if let Inject {
                base,
                index,
                data,
                enable,
            } = self.here.arrays[arm]
            {
                if base == other {
                    let guard = if invert {
                        self.model.expr(Expr::Unary(1, "~".into(), select))
                    } else {
                        select
                    };
                    let previous = enable.unwrap_or_else(|| self.one());
                    let gate = self.gate(previous, guard);
                    return self.array(Inject {
                        base,
                        index,
                        data,
                        enable: Some(gate),
                    });
                }
            }
        }
        self.array(Choice { select, yes, no })
    }
    fn depth(&self, mut array: usize) -> usize {
        loop {
            match &self.here.arrays[array] {
                Array::Memory(m) => return self.model.memories[*m].depth,
                Words(words) => return words.len(),
                Inject { base, .. } => array = *base,
                Choice { yes, .. } => array = *yes,
            }
        }
    }
    fn words(&mut self, array: usize) -> Res<Vec<Id>> {
        if let Words(items) = &self.here.arrays[array] {
            return Ok(items.to_vec());
        }
        let depth = expanded(self.depth(array))?;
        let bits = address_width(depth);
        (0..depth)
            .map(|i| {
                let addr = self.literal(i, bits);
                self.read_word(array, addr)
            })
            .collect()
    }
    pub(super) fn pack_array(&mut self, value: Data, width: u32) -> Res<Id> {
        if let Data::Bit(id) = value {
            if self.width(id) == width {
                return Ok(id);
            }
        }
        let mut words = self.words(value.array()?)?;
        words.reverse();
        Ok(self.model.expr(Expr::Concat(width, words)))
    }
    fn select(&mut self, words: &[Id], addr: Id, first: usize, last: usize) -> Id {
        if first == last {
            return words
                .get(first)
                .copied()
                .unwrap_or_else(|| self.literal(0, self.width(words[0])));
        }
        let middle = (first + last).div_ceil(2);
        let index = self.literal(middle, self.width(addr));
        let lower = self.model.expr(Expr::Binary(1, "<".into(), addr, index));
        let yes = self.select(words, addr, first, middle - 1);
        let no = self.select(words, addr, middle, last);
        self.mux(lower, yes, no)
    }
    fn order(&self, root: usize, except: Option<usize>) -> IndexSet<usize> {
        let mut done = IndexSet::new();
        let mut stack = vec![(root, false)];
        while let Some((i, finish)) = stack.pop() {
            if except == Some(i) || done.contains(&i) {
                continue;
            }
            if finish {
                done.insert(i);
                continue;
            }
            stack.push((i, true));
            match self.here.arrays[i] {
                Choice { yes, no, .. } => stack.extend([(no, false), (yes, false)]),
                Inject { base, .. } => stack.push((base, false)),
                _ => (),
            }
        }
        done
    }
    pub(super) fn read_word(&mut self, array: usize, addr: Id) -> Res<Id> {
        let mut seen = HashMap::new();
        for i in self.order(array, None) {
            let word = match self.here.arrays[i].clone() {
                Array::Memory(index) => {
                    let mem = &self.model.memories[index];
                    self.model
                        .expr(Expr::MemoryRead(mem.width, mem.name.clone(), addr))
                }
                Inject {
                    base,
                    index,
                    data,
                    enable,
                } => {
                    let mut hit = self.model.expr(Expr::Binary(1, "==".into(), addr, index));
                    if let Some(en) = enable {
                        hit = self.gate(hit, en)
                    }
                    self.mux(hit, data, seen[&base])
                }
                Choice { select, yes, no } => self.mux(select, seen[&yes], seen[&no]),
                Words(words) => {
                    if words.is_empty() {
                        return Err("Cannot read empty array".into());
                    }
                    if let Expr::Literal(_, n) = &self.model.exprs[addr] {
                        let index = n.parse::<usize>().unwrap_or(usize::MAX);
                        self.select(&words, addr, index, index)
                    } else {
                        let high = 1usize
                            .checked_shl(self.width(addr))
                            .map_or(usize::MAX, |n| n - 1);
                        self.select(&words, addr, 0, words.len().min(high))
                    }
                }
            };
            seen.insert(i, word);
        }
        Ok(seen[&array])
    }
    fn merge(&mut self, enables: &mut HashMap<usize, Id>, array: usize, mut active: Id) {
        if let Some(&previous) = enables.get(&array) {
            if previous == active || previous == self.one() {
                return;
            }
            if active != self.one() {
                let both = self
                    .model
                    .expr(Expr::Binary(1, "|".into(), previous, active));
                let name = self.fresh("array_enable");
                active = self.wire(name, both);
            }
        }
        enables.insert(array, active);
    }
    fn write(&mut self, m: usize, clock: &str, addr: Id, data: Id, enable: Id) {
        self.model.write_ports.push(Write {
            memory: self.model.memories[m].name.clone(),
            clock: clock.into(),
            addr,
            data,
            enable,
        });
    }
    pub(super) fn array_register(&mut self, op: &Operation) -> Res<()> {
        if op.operands.len() != 2 {
            return Err(self.unsupported(op, "unhandled array control"));
        }
        let mem = self.here.get(op.output()?.id)?.array()?;
        let m = self.storage_for(mem)?;
        let clk = self.bit(op.operands[1])?;
        let clock = self.materialize(clk, &format!("{}_clock", self.model.memories[m].name));
        let root = self.value(op.operands[0])?.array()?;
        let order = self.order(root, Some(mem));
        let mut enables = HashMap::from([(root, self.one())]);
        for &i in order.iter().rev() {
            let active = enables[&i];
            match self.here.arrays[i] {
                Inject { base, .. } if base != mem => self.merge(&mut enables, base, active),
                Choice { select, yes, no } => {
                    let inverse = self.model.expr(Expr::Unary(1, "~".into(), select));
                    for (src, condition) in [(yes, select), (no, inverse)] {
                        if src != mem {
                            let en = self.gate(active, condition);
                            self.merge(&mut enables, src, en);
                        }
                    }
                }
                _ => (),
            }
        }
        for i in order {
            let mut active = enables[&i];
            match self.here.arrays[i] {
                Choice { .. } => (),
                Inject {
                    index,
                    data,
                    enable,
                    ..
                } => {
                    if let Some(e) = enable {
                        active = self.gate(active, e)
                    }
                    self.write(m, &clock, index, data, active);
                }
                _ => {
                    let depth = expanded(self.model.memories[m].depth)?;
                    for j in 0..depth {
                        let addr = self.literal(j, address_width(depth));
                        let data = self.read_word(i, addr)?;
                        self.write(m, &clock, addr, data, active);
                    }
                }
            }
        }
        Ok(())
    }
}
