mod memory;
use super::*;
use std::fmt::Write;

// Selector chains remain references, including when they are connection sinks.
// Every computed value is materialized exactly once.
struct Value {
    text: String,
    reference: bool,
}

#[derive(Default)]
struct Scope {
    values: Vec<Value>,
    names: HashSet<String>,
    banks: indexmap::IndexMap<Id, memory::Bank>,
}

impl Scope {
    fn get(&self, id: Id) -> Result<&Value> {
        self.values
            .get(id)
            .ok_or_else(|| format!("Missing or forward value {id}"))
    }

    fn source(&self, id: Id) -> Result<&str> {
        let text = &self.get(id)?.text;
        if text.is_empty() {
            return Err(format!("Value {id} has no readable result"));
        }
        Ok(text)
    }

    fn sink(&self, id: Id) -> Result<&str> {
        let value = self.get(id)?;
        if !value.reference {
            return Err(format!("Value {id} is not a connection destination"));
        }
        Ok(&value.text)
    }

    fn declare(&mut self, name: &str) -> Result<()> {
        if !self.names.insert(ident(name)?.to_string()) {
            return Err(format!("Duplicate hardware declaration {name}"));
        }
        Ok(())
    }

    fn primitive(&self, name: &str, args: &[Id], params: &[u32], signed: bool) -> Result<String> {
        let arity = match name {
            "asUInt" | "asSInt" | "asClock" | "asAsyncReset" | "cvt" | "neg" | "not" | "andr"
            | "orr" | "xorr" => (1, 0),
            "pad" | "tail" | "head" | "shl" | "shr" => (1, 1),
            "bits" => (1, 2),
            "add" | "sub" | "add_wrap" | "sub_wrap" | "mul" | "div" | "rem" | "lt" | "leq"
            | "gt" | "geq" | "eq" | "neq" | "and" | "or" | "xor" | "cat" | "dshl" | "dshr" => {
                (2, 0)
            }
            "mux" => (3, 0),
            _ => return Err(format!("Unknown typed operation {name:?}")),
        };
        if arity != (args.len(), params.len()) {
            return Err(format!(
                "{name} expects {} operands and {} parameters",
                arity.0, arity.1
            ));
        }
        if params.iter().any(|p| *p > crate::MAX_WIDTH) || (name == "bits" && params[0] < params[1])
        {
            return Err(format!("Invalid {name} parameters {params:?}"));
        }
        let mut operands = args
            .iter()
            .map(|id| self.source(*id))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        for v in params {
            write!(operands, ", {v}").unwrap();
        }
        if let Some(op) = name.strip_suffix("_wrap") {
            let value = format!("tail({op}({operands}), 1)");
            return Ok(if signed {
                format!("asSInt({value})")
            } else {
                value
            });
        }
        if signed {
            return Err("Only wrapping operations take a signed result flag".into());
        }
        Ok(format!("{name}({operands})"))
    }

    fn item(
        &mut self,
        op: &Operation,
        modules: &HashSet<String>,
        out: &mut String,
        loc: &str,
    ) -> Result<()> {
        use Operation::*;
        let mut reference = true;
        let text = match op {
            Memory { .. } | Read { .. } | Write { .. } => {
                reference = false;
                self.memory_item(op, out, loc)?
            }
            Input { name, r#type } | Output { name, r#type } | Wire { name, r#type } => {
                self.declare(name)?;
                let kind = match op {
                    Input { .. } => "input",
                    Output { .. } => "output",
                    _ => "wire",
                };
                writeln!(out, "    {kind} {name}: {}{loc}", r#type.render()?).unwrap();
                // Inputs can have flipped members. CIRCT checks direction on the selected leaf.
                name.clone()
            }
            Reg {
                name,
                r#type,
                clock,
                reset,
                init,
            } => {
                self.declare(name)?;
                let ty = r#type.render()?;
                let clk = self.source(*clock)?;
                match (reset, init) {
                    (None, None) => writeln!(out, "    reg {name}: {ty}, {clk}{loc}"),
                    (Some(r), Some(i)) => writeln!(
                        out,
                        "    regreset {name}: {ty}, {clk}, {}, {}{loc}",
                        self.source(*r)?,
                        self.source(*i)?
                    ),
                    _ => {
                        return Err(format!(
                            "Register {name} needs both a reset and an initial value"
                        ))
                    }
                }
                .unwrap();
                name.clone()
            }
            Instance { name, module } => {
                self.declare(name)?;
                if !modules.contains(module.as_str()) {
                    return Err(format!("Missing definition {module} for {name}"));
                }
                writeln!(out, "    inst {name} of {module}{loc}").unwrap();
                name.clone()
            }
            Literal { r#type, value } => {
                reference = false;
                r#type.literal(value)?
            }
            Field { arg, name } => {
                let base = self.get(*arg)?;
                reference = base.reference;
                format!("{}.{}", base.text, ident(name)?)
            }
            At { arg, index } => {
                let base = self.get(*arg)?;
                reference = base.reference;
                format!("{}[{index}]", base.text)
            }
            Index { arg, by } => {
                let base = self.get(*arg)?;
                reference = base.reference;
                format!("{}[{}]", base.text, self.source(*by)?)
            }
            Node { name, arg } => {
                self.declare(name)?;
                reference = false;
                writeln!(out, "    node {name} = {}{loc}", self.source(*arg)?).unwrap();
                name.clone()
            }
            Prim {
                name,
                args,
                params,
                signed,
            } => {
                let symbol = format!("_circt_{}", self.values.len());
                self.declare(&symbol)?;
                reference = false;
                let rhs = self.primitive(name, args, params, *signed)?;
                writeln!(out, "    node {symbol} = {rhs}{loc}").unwrap();
                symbol
            }
        };
        self.values.push(Value { text, reference });
        Ok(())
    }

    fn statements(
        &self,
        body: &[Statement],
        depth: usize,
        out: &mut String,
        files: &mut IndexSet<String>,
    ) -> Result<()> {
        let pad = " ".repeat(depth);
        if body.is_empty() {
            writeln!(out, "{pad}skip").unwrap();
        }
        for s in body {
            let loc = location(files, &s.loc)?;
            match &s.action {
                Action::Connect { dst, src } => writeln!(
                    out,
                    "{pad}connect {}, {}{loc}",
                    self.sink(*dst)?,
                    self.source(*src)?
                )
                .unwrap(),
                Action::Invalidate { dst } => {
                    writeln!(out, "{pad}invalidate {}{loc}", self.sink(*dst)?).unwrap()
                }
                Action::When {
                    cond,
                    then,
                    otherwise,
                } => {
                    writeln!(out, "{pad}when {}:{loc}", self.source(*cond)?).unwrap();
                    self.statements(then, depth + 2, out, files)?;
                    if !otherwise.is_empty() {
                        writeln!(out, "{pad}else:").unwrap();
                        self.statements(otherwise, depth + 2, out, files)?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl Module {
    pub(super) fn emit(
        &self,
        top: &str,
        modules: &HashSet<String>,
        out: &mut String,
        files: &mut IndexSet<String>,
    ) -> Result<()> {
        let public = if self.name == top { "public " } else { "" };
        writeln!(
            out,
            "  {public}module {}:{}",
            self.name,
            location(files, &self.loc)?
        )
        .unwrap();
        let mut scope = Scope::default();
        let mut ports = String::new();
        let mut body = String::new();
        for (id, item) in self.items.iter().enumerate() {
            let loc = location(files, &item.loc)?;
            let target = if matches!(
                item.operation,
                Operation::Input { .. } | Operation::Output { .. }
            ) {
                &mut ports
            } else {
                &mut body
            };
            scope
                .item(&item.operation, modules, target, &loc)
                .map_err(|e| format!("value {id}{loc}: {e}"))?;
        }
        out.push_str(&ports);
        scope.emit_banks(out)?;
        out.push_str(&body);
        scope.connect_banks(out)?;
        scope.statements(&self.body, 4, out, files)
    }
}
