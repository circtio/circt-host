//! A clocked read is a register sampling the old word. All asynchronous
//! outputs are declared before computing any addresses or write data.
use crate::emit::{integer, wrap, Emitter, Result};
use crate::expr::{literal, resize};
use crate::{Expr, Id, Memory, Width, Write as WritePort};
use indexmap::IndexMap;
use num_bigint::BigUint;
use num_traits::Zero;
use std::fmt::Write;

const SMALL_ROM: usize = 512;

pub(crate) struct Storage {
    memory: Memory,
    name: String,
    reads: Vec<Id>,
    writes: Vec<WritePort>,
    image: Option<BigUint>,
}

fn port(kind: &str, index: usize, count: usize) -> String {
    if count == 1 {
        kind.to_owned()
    } else {
        let digits = (count - 1).to_string().len();
        format!("{kind}{index:0digits$}")
    }
}

impl Storage {
    fn rom(&self) -> bool {
        self.writes.is_empty()
    }
    fn vector(&self) -> bool {
        self.rom() || self.image.is_some()
    }
    fn address_width(&self) -> Width {
        (usize::BITS - (self.memory.depth - 1).leading_zeros()).max(1)
    }
    fn check_bounds(&self, width: Width) -> bool {
        width > self.address_width()
            || !self.memory.depth.is_power_of_two()
            || self.memory.depth == 1
    }
    fn reader(&self, i: usize) -> String {
        format!("{}.{}", self.name, port("read", i, self.reads.len()))
    }
    fn writer(&self, i: usize) -> String {
        format!("{}.{}", self.name, port("write", i, self.writes.len()))
    }
}

// Keep word zero at the low end. Accumulate little-endian limbs only once,
// including for RAM words crossing a 32-bit boundary.
fn initial_image(memory: &Memory) -> Result<Option<BigUint>> {
    let count = memory.initial_data.len().min(memory.depth);
    if count == 0 {
        return Ok(None);
    }
    let bits = memory.width as usize;
    let length = count.checked_mul(bits).ok_or("Memory image is too large")?;
    let mut limbs = Vec::new();
    limbs
        .try_reserve_exact(length.div_ceil(32))
        .map_err(|_| "Memory image is too large")?;
    limbs.resize(length.div_ceil(32), 0u32);
    for (i, raw) in memory.initial_data.iter().take(count).enumerate() {
        if raw == "0" {
            continue;
        }
        let word = wrap(integer(raw)?, memory.width)?;
        let base = i * bits / 32;
        let shift = i * bits % 32;
        for (j, limb) in word.iter_u32_digits().enumerate() {
            limbs[base + j] |= limb << shift;
            if shift != 0 && base + j + 1 < limbs.len() {
                limbs[base + j + 1] |= limb >> (32 - shift);
            }
        }
    }
    Ok(Some(BigUint::new(limbs)))
}

impl Emitter<'_> {
    pub fn prepare_memories(&mut self, read_ids: Vec<Id>) -> Result<Vec<Storage>> {
        let mut reads = IndexMap::<String, Vec<Id>>::new();
        for id in read_ids {
            if let Expr::MemoryRead(_, name, _) = &self.m.exprs[id] {
                reads.entry(name.clone()).or_default().push(id);
            }
        }
        let mut writes = IndexMap::<String, Vec<WritePort>>::new();
        for write in std::mem::take(&mut self.m.write_ports) {
            writes.entry(write.memory.clone()).or_default().push(write);
        }
        let mut storage = Vec::new();
        for memory in std::mem::take(&mut self.m.memories) {
            let key = &memory.name;
            let readers = reads.swap_remove(key).unwrap_or_default();
            let writers = writes.swap_remove(key).unwrap_or_default();
            if memory.depth == 0 {
                return Err(format!("Invalid FIRRTL memory depth for {key}"));
            }
            if !crate::valid_width(memory.width) {
                return Err(format!("Invalid FIRRTL memory width for {key}"));
            }
            if readers.is_empty() && writers.is_empty() {
                continue;
            }
            if writers.is_empty() && memory.depth > SMALL_ROM {
                let mut zero = true;
                for word in &memory.initial_data {
                    if !integer(word)?.is_zero() {
                        zero = false;
                        break;
                    }
                }
                if zero {
                    for id in readers {
                        self.read_data
                            .insert(id, literal("0", self.m.exprs[id].width())?);
                    }
                    continue;
                }
            }
            let name = self.fresh(key)?;
            let image = if writers.is_empty() {
                None
            } else {
                initial_image(&memory)?
            };
            if image.is_some() && writers.iter().any(|w| w.clock != writers[0].clock) {
                return Err(format!(
                    "CIRCT cannot inline initial data for multi-clock memory {key}"
                ));
            }
            storage.push(Storage {
                memory,
                name,
                reads: readers,
                writes: writers,
                image,
            });
        }
        if !reads.is_empty() || !writes.is_empty() {
            let mut missing = reads.keys().cloned().collect::<Vec<_>>();
            missing.extend(
                writes
                    .keys()
                    .filter(|name| !reads.contains_key(*name))
                    .cloned(),
            );
            return Err(format!(
                "Undeclared FIRRTL memories: {}",
                missing.join(", ")
            ));
        }
        Ok(storage)
    }

    pub fn declare_memories(&mut self, storage: &[Storage]) -> Result<()> {
        for s in storage {
            let name = &s.name;
            let width = s.memory.width;
            let depth = s.memory.depth;
            if s.rom() {
                writeln!(&mut self.lines, "    wire {name}: UInt<{width}>[{depth}]").unwrap();
                if depth > 1 {
                    self.attribute(Some(name), format!("circt_rb_rom_v1_{name}"));
                }
                for i in 0..depth {
                    let word = s.memory.initial_data.get(i).map_or("0", String::as_str);
                    writeln!(
                        &mut self.lines,
                        "    connect {name}[{i}], {}",
                        literal(word, width)?
                    )
                    .unwrap();
                }
            } else if let Some(image) = &s.image {
                let clock = self.clock(&s.writes[0].clock)?;
                writeln!(
                    &mut self.lines,
                    "    reg {name}: UInt<{width}>[{depth}], {clock}"
                )
                .unwrap();
                let bits = (width as u64)
                    .checked_mul(depth as u64)
                    .ok_or("Memory preset is too wide")?;
                self.preset(name, bits, image);
            } else {
                writeln!(&mut self.lines, "    mem {name}:").unwrap();
                writeln!(&mut self.lines, "      data-type => UInt<{width}>").unwrap();
                writeln!(&mut self.lines, "      depth => {depth}").unwrap();
                writeln!(&mut self.lines, "      read-latency => 0").unwrap();
                writeln!(&mut self.lines, "      write-latency => 1").unwrap();
                for i in 0..s.reads.len() {
                    writeln!(
                        &mut self.lines,
                        "      reader => {}",
                        port("read", i, s.reads.len())
                    )
                    .unwrap();
                }
                for i in 0..s.writes.len() {
                    writeln!(
                        &mut self.lines,
                        "      writer => {}",
                        port("write", i, s.writes.len())
                    )
                    .unwrap();
                }
                self.lines.push_str("      read-under-write => old\n");
            }
            for (i, &id) in s.reads.iter().enumerate() {
                let Expr::MemoryRead(bits, _, addr) = self.m.exprs[id] else {
                    unreachable!()
                };
                let data = if s.vector() || s.check_bounds(self.m.exprs[addr].width()) {
                    let wire = self.fresh(if s.rom() { "_rom_data" } else { "_ram_data" })?;
                    writeln!(&mut self.lines, "    wire {wire}: UInt<{width}>").unwrap();
                    self.read_wires.insert(id, wire.clone());
                    wire
                } else {
                    format!("{}.data", s.reader(i))
                };
                self.read_data.insert(id, resize(data, width, bits)?);
            }
        }
        Ok(())
    }

    // Compare the complete address before truncating, including excess
    // high bits on power-of-two memories. A failed guard suppresses writes
    // and returns zero on reads, including unused encodings of padded RAM.
    fn address(&mut self, s: &Storage, id: Id) -> Result<(String, Option<String>)> {
        let bits = s.address_width();
        let original = self.m.exprs[id].width();
        let width = bits.max(original);
        let full = self.resized(id, width)?;
        let addr = resize(full.clone(), width, bits)?;
        if !s.check_bounds(original) {
            return Ok((addr, None));
        }
        let valid = self.fresh("_addr_valid")?;
        let depth = literal(&s.memory.depth.to_string(), width)?;
        writeln!(&mut self.lines, "    node {valid} = lt({full}, {depth})").unwrap();
        let zero = literal("0", bits)?;
        let safe = if s.memory.depth == 1 {
            zero
        } else {
            format!("mux({valid}, {addr}, {zero})")
        };
        Ok((safe, Some(valid)))
    }

    fn read_clock(&self, s: &Storage, id: Id, addr: Id) -> Result<String> {
        if let Some(clk) = self.read_clocks.get(&id) {
            return self.clock(clk);
        }
        let source = &self.m.exprs[addr];
        let matched = s.writes.iter().find(|write| {
            write.addr == addr
                || matches!((&self.m.exprs[write.addr], source),
                (Expr::Signal(_, a), Expr::Signal(_, b)) if a == b)
        });
        self.clock(&matched.unwrap_or(&s.writes[0]).clock)
    }

    pub fn connect_memories(&mut self, storage: &[Storage]) -> Result<()> {
        for s in storage {
            let width = s.memory.width;
            for (i, &id) in s.reads.iter().enumerate() {
                let Expr::MemoryRead(_, _, source) = self.m.exprs[id] else {
                    unreachable!()
                };
                let (addr, valid) = self.address(s, source)?;
                let mut data = if s.vector() {
                    format!("{}[{addr}]", s.name)
                } else {
                    let pin = s.reader(i);
                    let clock = self.read_clock(s, id, source)?;
                    writeln!(&mut self.lines, "    connect {pin}.clk, {clock}").unwrap();
                    writeln!(&mut self.lines, "    connect {pin}.en, UInt<1>(1)").unwrap();
                    writeln!(&mut self.lines, "    connect {pin}.addr, {addr}").unwrap();
                    format!("{pin}.data")
                };
                if let Some(wire) = self.read_wires.get(&id) {
                    if let Some(valid) = valid {
                        data = format!("mux({valid}, {data}, {})", literal("0", width)?);
                    }
                    writeln!(&mut self.lines, "    connect {wire}, {data}").unwrap();
                }
            }
            for (i, write) in s.writes.iter().enumerate() {
                let (addr, valid) = self.address(s, write.addr)?;
                let data = self.resized(write.data, width)?;
                let mut enable = self.resized(write.enable, 1)?;
                if let Some(valid) = valid {
                    enable = format!("and({valid}, {enable})");
                }
                if s.vector() {
                    writeln!(
                        &mut self.lines,
                        "    when {enable}:\n      connect {}[{addr}], {data}",
                        s.name
                    )
                    .unwrap();
                } else {
                    let pin = s.writer(i);
                    let clock = self.clock(&write.clock)?;
                    writeln!(&mut self.lines, "    connect {pin}.clk, {clock}").unwrap();
                    writeln!(&mut self.lines, "    connect {pin}.en, {enable}").unwrap();
                    writeln!(&mut self.lines, "    connect {pin}.addr, {addr}").unwrap();
                    writeln!(&mut self.lines, "    connect {pin}.mask, UInt<1>(1)").unwrap();
                    writeln!(&mut self.lines, "    connect {pin}.data, {data}").unwrap();
                }
            }
        }
        Ok(())
    }
}
