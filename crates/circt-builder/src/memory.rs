//! A clocked read is a register sampling the old word. All asynchronous
//! outputs are declared before computing any addresses or write data.
use crate::common::{integer, unsigned, wrap, Result};
use crate::normalize::{uint, Adapter};
use crate::typed::{self, Action, Operation, ReadUnderWrite, Type};
use crate::{Expr, Id, Memory, Width, Write as WritePort};
use indexmap::IndexMap;
use num_bigint::BigUint;
use num_traits::Zero;

const SMALL_ROM: usize = 512;

pub(crate) struct Storage {
    memory: Memory,
    name: String,
    reads: Vec<Id>,
    writes: Vec<WritePort>,
    image: Option<BigUint>,
}

impl Storage {
    fn rom(&self) -> bool {
        self.writes.is_empty()
    }
    fn address_width(&self) -> Width {
        (usize::BITS - (self.memory.depth - 1).leading_zeros()).max(1)
    }
    fn check_bounds(&self, width: Width) -> bool {
        width > self.address_width()
            || !self.memory.depth.is_power_of_two()
            || self.memory.depth == 1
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

impl Adapter<'_> {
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
                        let zero = self.literal("0", self.m.exprs[id].width())?;
                        self.read_data.insert(id, zero);
                    }
                    continue;
                }
            }
            let depth = u32::try_from(memory.depth)
                .map_err(|_| format!("FIRRTL memory {key} is too deep"))?;
            if (writers.is_empty() || !memory.initial_data.is_empty())
                && u64::from(memory.width) * u64::from(depth) > u64::from(crate::MAX_WIDTH)
            {
                return Err(format!(
                    "Memory image {key} is too wide for a packed preset"
                ));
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

    // Allocate every read result first. This permits one memory's address
    // or write data to reference a later memory without forward item IDs.
    pub fn declare_memories(&mut self, storage: &[Storage]) -> Result<()> {
        for s in storage {
            for &id in &s.reads {
                let name = self.fresh(if s.rom() { "_rom_data" } else { "_ram_data" })?;
                let r#type = uint(self.m.exprs[id].width());
                let wire = self.item(Operation::Wire { name, r#type }, None);
                self.read_data.insert(id, wire);
            }
        }
        Ok(())
    }

    fn bank(&mut self, s: &mut Storage) -> Result<Id> {
        let name = s.name.clone();
        let width = s.memory.width;
        let depth = s.memory.depth as u32;
        if let Some(image) = &s.image {
            let r#type = Type::Vec {
                length: depth,
                element: Box::new(uint(width)),
            };
            // This image is one vector in the HW dialect. Preserve its
            // compact little-endian metadata instead of a register per word.
            let bits = u64::from(width) * u64::from(depth);
            self.attribute(&name, format!("circt_rb_preset_v1_{bits}_{image:x}"));
            let clock = self.clock(&s.writes[0].clock)?;
            return Ok(self.item(
                Operation::Reg {
                    name,
                    r#type,
                    clock,
                    reset: None,
                    init: None,
                    preset: None,
                },
                None,
            ));
        }
        let initial = if s.rom() {
            if depth > 1 {
                self.attribute(&name, format!("circt_rb_rom_v1_{name}"));
            }
            let mut words = std::mem::take(&mut s.memory.initial_data);
            words.truncate(depth as usize);
            for word in &mut words {
                *word = unsigned(word, width)?;
            }
            words.resize_with(depth as usize, || "0".to_owned());
            Some(words)
        } else {
            None
        };
        Ok(self.item(
            Operation::Memory {
                name,
                r#type: uint(width),
                depth,
                sync: false,
                read_under_write: ReadUnderWrite::Old,
                initial,
            },
            None,
        ))
    }

    // Compare the complete address before truncating, including excess
    // high bits on power-of-two memories. A failed guard suppresses writes
    // and returns zero on reads, including unused encodings of padded RAM.
    fn address(&mut self, s: &Storage, id: Id) -> Result<(Id, Option<Id>)> {
        let bits = s.address_width();
        let original = self.m.exprs[id].width();
        let width = bits.max(original);
        let full = self.resized(id, width)?;
        let addr = self.resize(full, width, bits)?;
        if !s.check_bounds(original) {
            return Ok((addr, None));
        }
        let depth = self.literal(&s.memory.depth.to_string(), width)?;
        let valid = self.prim("lt", vec![full, depth], vec![]);
        let zero = self.literal("0", bits)?;
        let safe = if s.memory.depth == 1 {
            zero
        } else {
            self.prim("mux", vec![valid, addr, zero], vec![])
        };
        Ok((safe, Some(valid)))
    }

    fn read_clock(&mut self, s: &Storage, id: Id, addr: Id) -> Result<Id> {
        if let Some(clk) = self.read_clocks.get(&id).cloned() {
            return self.clock(&clk);
        }
        if s.rom() {
            // Reads are combinational. The uniform typed read operation
            // still needs a clock operand, so tie it low.
            let zero = self.literal("0", 1)?;
            return Ok(self.prim("asClock", vec![zero], vec![]));
        }
        let source = &self.m.exprs[addr];
        let matched = s.writes.iter().find(|write| {
            write.addr == addr
                || matches!((&self.m.exprs[write.addr], source),
                (Expr::Signal(_, a), Expr::Signal(_, b)) if a == b)
        });
        self.clock(&matched.unwrap_or(&s.writes[0]).clock)
    }

    pub fn connect_memories(&mut self, storage: &mut [Storage]) -> Result<()> {
        for s in storage {
            let memory = self.bank(s)?;
            let width = s.memory.width;
            for &id in &s.reads {
                let Expr::MemoryRead(bits, _, source) = self.m.exprs[id] else {
                    unreachable!()
                };
                let (addr, valid) = self.address(s, source)?;
                let mut data = if s.image.is_some() {
                    self.item(
                        Operation::Index {
                            arg: memory,
                            by: addr,
                        },
                        None,
                    )
                } else {
                    let clock = self.read_clock(s, id, source)?;
                    let enable = self.literal("1", 1)?;
                    self.item(
                        Operation::Read {
                            memory,
                            addr,
                            enable,
                            clock,
                        },
                        None,
                    )
                };
                if let Some(valid) = valid {
                    let zero = self.literal("0", width)?;
                    data = self.prim("mux", vec![valid, data, zero], vec![]);
                }
                let data = self.resize(data, width, bits)?;
                self.connect(self.read_data[&id], data, None);
            }
            for write in &s.writes {
                let (addr, valid) = self.address(s, write.addr)?;
                let data = self.resized(write.data, width)?;
                let mut enable = self.resized(write.enable, 1)?;
                if let Some(valid) = valid {
                    enable = self.prim("and", vec![valid, enable], vec![]);
                }
                if s.image.is_some() {
                    let dst = self.item(
                        Operation::Index {
                            arg: memory,
                            by: addr,
                        },
                        None,
                    );
                    self.graph.body.push(typed::Statement {
                        loc: None,
                        action: Action::When {
                            cond: enable,
                            then: vec![typed::Statement {
                                loc: None,
                                action: Action::Connect { dst, src: data },
                            }],
                            otherwise: vec![],
                        },
                    });
                } else {
                    let clock = self.clock(&write.clock)?;
                    self.item(
                        Operation::Write {
                            memory,
                            addr,
                            enable,
                            clock,
                            data,
                        },
                        None,
                    );
                }
            }
        }
        Ok(())
    }
}
