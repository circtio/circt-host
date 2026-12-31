//! Preserve the inferred FIRRTL memory port modes and read-under-write
//! semantics. Lower write-first reads to a registered address and async read.
use super::*;
use num_traits::One;

type Fields = IndexMap<String, Val>;

pub(super) struct Memory {
    name: String,
    read: usize,
    mode: &'static str,
    ports: Vec<Fields>,
}

impl Component<'_> {
    pub(super) fn memory(&mut self, op: &Operation) -> Result<()> {
        let name = op.attr("name")?;
        let read = op.index("readLatency")?;
        let write = op.index("writeLatency")?;
        if read > 1 || write != 1 {
            return Err(format!(
                "Unsupported memory latencies (read {read}, write {write})"
            ));
        }
        self.remember(name, op);
        self.uninitialized(name);
        let mut ports = vec![];
        for (i, result) in op.results.iter().enumerate() {
            let port = self.signal(
                &result.type_info,
                &format!("{name}_{}", port_name(op, i)?),
                false,
            )?;
            let mut fields = Fields::new();
            let members = result
                .type_info
                .fields
                .as_ref()
                .ok_or("Missing FIRRTL memory fields")?;
            for (member, field) in members.iter().zip(port.parts()?) {
                if field.children.is_some() {
                    return Err("Aggregate memory elements unsupported".into());
                }
                self.memory_fields.insert(field.key()?.into());
                fields.insert(member.name.clone(), field.clone());
            }
            if ["addr", "clk", "data", "en"]
                .iter()
                .any(|f| !fields.contains_key(*f))
                || fields.len() != 4 + usize::from(fields.contains_key("mask"))
            {
                return Err("Combined read/write memory port unsupported".into());
            }
            self.values.insert(result.id, port);
            ports.push(fields);
        }
        let width = ports.first().ok_or("Missing FIRRTL memory port")?["data"].width()?;
        let mode = match op.attr("ruw")? {
            "#firrtl<ruwbehavior New>" => "new",
            "#firrtl<ruwbehavior Old>" => "old",
            "#firrtl<ruwbehavior Undefined>" => "undefined",
            _ => return Err("Unrecognized FIRRTL memory read-under-write policy".into()),
        };
        let depth = op.index("depth")?;
        let mut info = json!({"depth":depth,"readLatency":read,"writeLatency":write,"width":width});
        if read == 1 {
            info["readUnderWrite"] = json!(mode)
        }
        self.metadata["memories"][name] = info;
        self.storage
            .push(json!({"kind":"memory","name":name,"depth":depth,"width":width}));
        self.memories.push(Memory {
            name: name.into(),
            read,
            mode,
            ports,
        });
        Ok(())
    }

    fn memory_input(&mut self, field: &Signal) -> Result<String> {
        let key = field.key()?;
        if let Some(name) = &self.driver(key)?.name {
            return Ok(name.clone());
        }
        self.wires.insert(key.into(), field.width()?);
        self.memory_fields.remove(key);
        Ok(key.into())
    }

    fn registered_address(&mut self, port: &Fields, addr: &str) -> Result<String> {
        let address = &port["addr"];
        let key = format!("{}_q", address.key()?);
        let latched = self.signal(&address.ty, &key, true)?;
        let clock = self.memory_input(&port["clk"])?;
        let enable = self.driver(port["en"].key()?)?;
        self.registers
            .insert(key.clone(), (self.symbol(&clock)?, None, None));
        let value = self
            .graph
            .select(&enable, &self.symbol(addr)?, &latched, &latched.ty)?;
        self.drivers.insert(key.clone(), value);
        self.uninitialized(&key);
        Ok(key)
    }

    pub(super) fn finish_memories(&mut self) -> Result<()> {
        for Memory {
            name,
            read,
            mode,
            ports,
        } in std::mem::take(&mut self.memories)
        {
            for port in ports {
                let data = &port["data"];
                let en = &port["en"];
                let mut addr = self.memory_input(&port["addr"])?;
                if let Some(mask) = port.get("mask") {
                    let enable = self.driver(en.key()?)?;
                    let mask = self.driver(mask.key()?)?;
                    if !mask.number.as_ref().is_some_and(One::is_one) {
                        let id = self
                            .graph
                            .add(Expr::Binary("and", enable.expr()?, mask.expr()?));
                        self.drivers
                            .insert(en.key()?.into(), Rc::new(Signal::new(&en.ty, Some(id))));
                    }
                    let clock = self.memory_input(&port["clk"])?;
                    let enable = self.memory_input(en)?;
                    let input = self.memory_input(data)?;
                    self.storage.push(json!({"kind":"sync_write","name":name,"clock":clock,"enable":enable,"addr":addr,"data":input}));
                } else if read == 1 && mode != "new" {
                    self.wires.insert(data.key()?.into(), data.width()?);
                    let clock = self.memory_input(&port["clk"])?;
                    let enable = self.memory_input(en)?;
                    self.storage.push(json!({"kind":"sync_read","name":name,"clock":clock,"enable":enable,"addr":addr,"data":data.key()?}));
                } else {
                    if read == 1 {
                        addr = self.registered_address(&port, &addr)?
                    }
                    self.wires.insert(data.key()?.into(), data.width()?);
                    let id = self.graph.add(Expr::MemoryRead(
                        name.clone(),
                        self.symbol(&addr)?.expr()?,
                        data.width()?,
                    ));
                    self.definitions
                        .insert(data.key()?.into(), Rc::new(Signal::new(&data.ty, Some(id))));
                }
            }
        }
        Ok(())
    }
}
