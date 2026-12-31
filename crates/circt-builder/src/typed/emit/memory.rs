//! Scalar banks are kept as real FIRRTL memories. An aggregate mask maps to
//! independent banks in the frontend. Use port registers and explicit bypass
//! for defined collisions: downstream RAM inference may otherwise pick a
//! different read-during-write policy.
use super::*;

pub(super) struct Bank {
    name: String,
    ty: String,
    loc: String,
    depth: u32,
    sync: bool,
    mode: ReadUnderWrite,
    image: Option<Vec<String>>,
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

impl Bank {
    fn registered(&self) -> bool {
        self.sync && (self.image.is_some() || self.mode != ReadUnderWrite::Undefined)
    }
}

impl Scope {
    pub(super) fn memory_item(
        &mut self,
        op: &Operation,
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
                if *depth == 0 || (!sync && *read_under_write != ReadUnderWrite::Undefined) {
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
                    let mut literals = Vec::with_capacity(words.len());
                    for (index, word) in words.iter().enumerate() {
                        self.declare(&image_cell(name, index))?;
                        literals.push(r#type.literal(word)?);
                    }
                    Some(literals)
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
                let symbol = format!("_circt_{id}");
                self.declare(&symbol)?;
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
            if bank.reads.is_empty() && bank.writes.is_empty() {
                return Err(format!("Memory {} has no ports", bank.name));
            }
            if bank.image.is_some() {
                continue;
            }
            let latency = u8::from(bank.sync && !bank.registered());
            writeln!(out, "    mem {}:{}\n      data-type => {}\n      depth => {}\n      read-latency => {latency}\n      write-latency => 1", bank.name, bank.loc, bank.ty, bank.depth).unwrap();
            for i in 0..bank.reads.len() {
                writeln!(out, "      reader => r{i}").unwrap();
            }
            for i in 0..bank.writes.len() {
                writeln!(out, "      writer => w{i}").unwrap();
            }
            writeln!(out, "      read-under-write => undefined").unwrap();
        }
        Ok(())
    }

    // Embed small images in FIRRTL so a saved circuit never relies on
    // a simulator's current directory or on a surviving $readmem file.
    // Read-only words are constants. Writable words are preset registers,
    // independent of run-time reset. Leave ordinary memories inferable.
    fn emit_image(&self, bank: &Bank, literals: &[String], out: &mut String) -> Result<()> {
        let (name, ty, loc, depth) = (&bank.name, &bank.ty, &bank.loc, bank.depth);
        writeln!(out, "    wire {name}: {ty}[{depth}]{loc}").unwrap();
        for (idx, literal) in literals.iter().enumerate() {
            if let Some(first) = bank.writes.first() {
                let cell = image_cell(name, idx);
                let clock = self.source(first.clock)?;
                writeln!(out, "    reg {cell}: {ty}, {clock}{loc}").unwrap();
                writeln!(out, "    connect {name}[{idx}], {cell}{loc}").unwrap();
                for w in &bank.writes {
                    if w.clock != first.clock {
                        return Err(format!(
                            "{name}: initialized write ports must share a clock"
                        ));
                    }
                    let (addr, en, data, origin) = (
                        self.source(w.addr)?,
                        self.source(w.enable)?,
                        &w.data,
                        &w.loc,
                    );
                    writeln!(out,"    when and({en}, eq({addr}, UInt({idx}))):{origin}\n      connect {cell}, {data}{origin}").unwrap();
                }
            } else {
                writeln!(out, "    connect {name}[{idx}], {literal}{loc}").unwrap();
            }
        }
        Ok(())
    }

    pub(super) fn connect_banks(&self, out: &mut String) -> Result<()> {
        for bank in self.banks.values() {
            if let Some(literals) = &bank.image {
                self.emit_image(bank, literals, out)?;
            }
            for (prefix, ports) in [("r", &bank.reads), ("w", &bank.writes)] {
                for (i, p) in ports.iter().enumerate() {
                    let target = format!("{}.{prefix}{i}", bank.name);
                    let loc = &p.loc;
                    let en = self.source(p.enable)?;
                    let addr = self.source(p.addr)?;
                    let clk = self.source(p.clock)?;
                    if bank.image.is_none() {
                        for (field, value) in [("addr", addr), ("clk", clk), ("en", en)] {
                            writeln!(out, "    connect {target}.{field}, {value}{loc}").unwrap();
                        }
                    } else if prefix == "w" {
                        continue;
                    }
                    if prefix == "w" {
                        writeln!(out,"    connect {target}.mask, UInt<1>(1){loc}\n    connect {target}.data, {}{loc}",p.data).unwrap();
                    } else {
                        let mut data = if bank.image.is_some() {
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
