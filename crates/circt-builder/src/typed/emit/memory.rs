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
        self.sync && self.mode != ReadUnderWrite::Undefined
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

    pub(super) fn connect_banks(&self, out: &mut String) -> Result<()> {
        for bank in self.banks.values() {
            for (prefix, ports) in [("r", &bank.reads), ("w", &bank.writes)] {
                for (i, p) in ports.iter().enumerate() {
                    let target = format!("{}.{prefix}{i}", bank.name);
                    let loc = &p.loc;
                    let en = self.source(p.enable)?;
                    let addr = self.source(p.addr)?;
                    let clk = self.source(p.clock)?;
                    for (field, value) in [("addr", addr), ("clk", clk), ("en", en)] {
                        writeln!(out, "    connect {target}.{field}, {value}{loc}").unwrap();
                    }
                    if prefix == "w" {
                        writeln!(out,"    connect {target}.mask, UInt<1>(1){loc}\n    connect {target}.data, {}{loc}",p.data).unwrap();
                    } else {
                        let mut data = format!("{target}.data");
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
