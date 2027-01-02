//! Scalar banks are kept as real FIRRTL memories. An aggregate mask maps to
//! independent banks in the frontend. Use port registers and explicit bypass
//! for defined collisions: downstream RAM inference may otherwise pick a
//! different read-during-write policy.
use super::*;

pub(super) struct Bank<'a> {
    name: String,
    ty: String,
    loc: String,
    depth: u32,
    sync: bool,
    mode: ReadUnderWrite,
    image: Option<(&'a Type, &'a [String])>,
    rom: bool,
    reads: Vec<Port>,
    writes: Vec<Port>,
}

struct Port {
    addr: Id,
    enable: Id,
    clock: Id,
    data: String,
    loc: String,
}

// CIRCT orders memory ports lexically. A fixed digit count keeps the
// last-declared writer last even when indices grow past nine.
fn port_name(prefix: &str, i: usize, count: usize) -> String {
    let digits = (count - 1).to_string().len();
    format!("{prefix}{i:0digits$}")
}

impl Bank<'_> {
    fn unused(&self) -> bool {
        self.reads.is_empty() && self.writes.is_empty()
    }

    fn registered(&self) -> bool {
        self.sync && (self.vector() || self.mode != ReadUnderWrite::Undefined)
    }

    fn vector(&self) -> bool {
        self.rom || self.image.is_some()
    }
}

impl<'a> Scope<'a> {
    pub(super) fn memory_item(
        &mut self,
        op: &'a Operation,
        out: &mut String,
        loc: &str,
    ) -> Result<String> {
        let id = self.values.len();
        match op {
            Operation::Memory {
                name,
                r#type,
                depth,
                sync,
                read_under_write,
                initial,
            } => {
                if *depth == 0 || (!sync && *read_under_write == ReadUnderWrite::New) {
                    return Err(format!(
                        "Invalid memory depth or read-under-write mode on {name}"
                    ));
                }
                if !matches!(
                    r#type,
                    Type::Uint { width: Some(1..) } | Type::Sint { width: Some(1..) } | Type::Bool
                ) {
                    return Err(format!("Memory bank {name} needs a sized scalar data type"));
                }
                let image = if let Some(words) = initial {
                    if words.len() != *depth as usize {
                        return Err(format!("Expected {depth} words for memory {name}"));
                    }
                    Some((r#type, words.as_slice()))
                } else {
                    None
                };
                self.declare(name)?;
                self.banks.insert(
                    id,
                    Bank {
                        name: name.clone(),
                        ty: r#type.render()?,
                        loc: loc.to_owned(),
                        depth: *depth,
                        sync: *sync,
                        mode: *read_under_write,
                        image,
                        rom: self.access.get(&id) == Some(&MemoryAccess::ReadOnly),
                        reads: vec![],
                        writes: vec![],
                    },
                );
                Ok(String::new())
            }
            Operation::Read {
                memory,
                addr,
                enable,
                clock,
            }
            | Operation::Write {
                memory,
                addr,
                enable,
                clock,
                ..
            } => {
                self.source(*addr)?;
                self.source(*enable)?;
                let clk = self.source(*clock)?.to_owned();
                let port = |data| Port {
                    addr: *addr,
                    enable: *enable,
                    clock: *clock,
                    data,
                    loc: loc.into(),
                };
                if let Operation::Write { data, .. } = op {
                    let data = self.source(*data)?.to_owned();
                    self.banks
                        .get_mut(memory)
                        .ok_or("Expected a previously declared memory")?
                        .writes
                        .push(port(data));
                    return Ok(String::new());
                }
                let symbol = self.temporary();
                let bank = self
                    .banks
                    .get_mut(memory)
                    .ok_or("Expected a previously declared memory")?;
                if bank.registered() {
                    writeln!(out, "    reg {symbol}: {}, {clk}{loc}", bank.ty).unwrap();
                } else {
                    writeln!(out, "    wire {symbol}: {}{loc}", bank.ty).unwrap();
                }
                bank.reads.push(port(symbol.clone()));
                Ok(symbol)
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn emit_banks(&self, out: &mut String) -> Result<()> {
        for bank in self.banks.values() {
            if bank.unused() || bank.vector() {
                continue;
            }
            let latency = u8::from(bank.sync && !bank.registered());
            writeln!(out, "    mem {}:{}\n      data-type => {}\n      depth => {}\n      read-latency => {latency}\n      write-latency => 1", bank.name, bank.loc, bank.ty, bank.depth).unwrap();
            for i in 0..bank.reads.len() {
                writeln!(
                    out,
                    "      reader => {}",
                    port_name("r", i, bank.reads.len())
                )
                .unwrap();
            }
            for i in 0..bank.writes.len() {
                writeln!(
                    out,
                    "      writer => {}",
                    port_name("w", i, bank.writes.len())
                )
                .unwrap();
            }
            let mode = if bank.mode == ReadUnderWrite::Old {
                "old"
            } else {
                "undefined"
            };
            writeln!(out, "      read-under-write => {mode}").unwrap();
        }
        Ok(())
    }

    // Store an initialized RAM as a single vector register. Its packed
    // attribute supplies power-on contents, independent of runtime reset.
    // Dynamic updates remain in declaration order to retain write priority.
    fn emit_image(
        &self,
        bank: &Bank,
        element: &Type,
        words: &[String],
        out: &mut String,
    ) -> Result<()> {
        let (name, ty, loc, depth) = (&bank.name, &bank.ty, &bank.loc, bank.depth);
        if let Some(first) = bank.writes.first() {
            let clock = self.source(first.clock)?;
            writeln!(out, "    reg {name}: {ty}[{depth}], {clock}{loc}").unwrap();
            for w in &bank.writes {
                if w.clock != first.clock {
                    return Err(format!(
                        "{name}: initialized write ports must share a clock"
                    ));
                }
                let addr = self.source(w.addr)?;
                let en = self.source(w.enable)?;
                writeln!(
                    out,
                    "    when {en}:{}\n      connect {name}[{addr}], {}{}",
                    w.loc, w.data, w.loc
                )
                .unwrap();
            }
        } else {
            writeln!(out, "    wire {name}: {ty}[{depth}]{loc}").unwrap();
            for (idx, word) in words.iter().enumerate() {
                let literal = element.literal(word)?;
                writeln!(out, "    connect {name}[{idx}], {literal}{loc}").unwrap();
            }
        }
        Ok(())
    }

    pub(super) fn connect_banks(&self, out: &mut String) -> Result<()> {
        for bank in self.banks.values() {
            if bank.unused() {
                continue;
            }
            if let Some((element, words)) = bank.image {
                self.emit_image(bank, element, words, out)?;
            } else if bank.rom {
                // A writerless FIRRTL mem folds to constant zero before a
                // simulator can load it. Preserve one named, uninitialized
                // vector. CIRCT lowers it to the same zero image in two-state
                // hardware without emitting one connect per word.
                let (name, ty, loc, depth) = (&bank.name, &bank.ty, &bank.loc, bank.depth);
                writeln!(
                    out,
                    "    wire {name}: {ty}[{depth}]{loc}\n    invalidate {name}{loc}"
                )
                .unwrap();
            }
            for (prefix, ports) in [("r", &bank.reads), ("w", &bank.writes)] {
                for (i, p) in ports.iter().enumerate() {
                    let target = format!("{}.{}", bank.name, port_name(prefix, i, ports.len()));
                    let loc = &p.loc;
                    let en = self.source(p.enable)?;
                    let addr = self.source(p.addr)?;
                    let clk = self.source(p.clock)?;
                    if !bank.vector() {
                        for (field, value) in [("addr", addr), ("clk", clk), ("en", en)] {
                            writeln!(out, "    connect {target}.{field}, {value}{loc}").unwrap();
                        }
                    } else if prefix == "w" {
                        continue;
                    }
                    if prefix == "w" {
                        writeln!(out,"    connect {target}.mask, UInt<1>(1){loc}\n    connect {target}.data, {}{loc}",p.data).unwrap();
                    } else {
                        let mut data = if bank.vector() {
                            format!("{}[{addr}]", bank.name)
                        } else {
                            format!("{target}.data")
                        };
                        if bank.mode == ReadUnderWrite::New {
                            for w in &bank.writes {
                                if w.clock != p.clock {
                                    return Err(format!(
                                        "{}: write-first ports must share a clock",
                                        bank.name
                                    ));
                                }
                                data = format!(
                                    "mux(and({}, eq({addr}, {})), {}, {data})",
                                    self.source(w.enable)?,
                                    self.source(w.addr)?,
                                    w.data
                                );
                            }
                        }
                        let indent = if bank.registered() {
                            writeln!(out, "    when {en}:{loc}").unwrap();
                            "  "
                        } else {
                            ""
                        };
                        writeln!(out, "    {indent}connect {}, {data}{loc}", p.data).unwrap();
                    }
                }
            }
        }
        Ok(())
    }
}
