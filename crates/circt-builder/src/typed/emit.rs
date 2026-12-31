mod memory;
use super::*;
use std::fmt::Write;

// Selector chains remain references, including when they are connection sinks.
// Every computed value is materialized exactly once.
#[derive(Clone)]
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
        files: &mut IndexSet<String>,
    ) -> Result<()> {
        use Operation::*;
        let mut reference = true;
        let text = match op {
            Choice {
                name,
                module,
                option,
                choices,
            } => {
                self.declare(name)?;
                if !modules.contains(module) {
                    return Err(format!("Missing default module {module}"));
                }
                writeln!(
                    out,
                    "    instchoice {name} of {module}, {} :",
                    ident(option)?
                )
                .unwrap();
                for (case, implementation) in choices {
                    if !modules.contains(implementation) {
                        return Err(format!("Missing choice module {implementation}"));
                    }
                    writeln!(out, "      {} => {implementation}", ident(case)?).unwrap()
                }
                name.clone()
            }
            Probe { arg, writable } => {
                reference = false;
                let tag = if *writable { "rwprobe" } else { "probe" };
                format!("{tag}({})", self.sink(*arg)?)
            }
            ReadProbe { arg } => {
                reference = false;
                let symbol = format!("_circt_{}", self.values.len());
                self.declare(&symbol)?;
                writeln!(out, "    node {symbol} = read({}){loc}", self.source(*arg)?).unwrap();
                symbol
            }
            Intrinsic {
                name,
                args,
                parameters,
                r#type,
            } => {
                reference = false;
                ident(name)?;
                let mut text = format!("intrinsic({name}");
                if !parameters.is_empty() {
                    let fields = parameters
                        .iter()
                        .map(|(key, p)| Ok(format!("{} = {}", ident(key)?, p.render()?)))
                        .collect::<Result<Vec<_>>>()?;
                    write!(text, "<{}>", fields.join(", ")).unwrap();
                }
                if let Some(ty) = r#type {
                    write!(text, " : {}", ty.render()?).unwrap()
                }
                for arg in args {
                    write!(text, ", {}", self.source(*arg)?).unwrap()
                }
                text.push(')');
                if r#type.is_some() {
                    let symbol = format!("_circt_{}", self.values.len());
                    self.declare(&symbol)?;
                    writeln!(out, "    node {symbol} = {text}{loc}").unwrap();
                    symbol
                } else {
                    writeln!(out, "    {text}{loc}").unwrap();
                    String::new()
                }
            }
            Contract { name, arg, items } => {
                self.declare(name)?;
                let src = self.source(*arg)?;
                writeln!(out, "    contract {name} = {src} :{loc}").unwrap();
                let mut inner = Scope {
                    values: self.values.clone(),
                    names: self.names.clone(),
                    ..Scope::default()
                };
                inner.values.push(Value {
                    text: name.clone(),
                    reference: false,
                });
                let mut region = String::new();
                for item in items {
                    if !matches!(
                        item.operation,
                        Literal { .. }
                            | Prim { .. }
                            | Node { .. }
                            | Field { .. }
                            | At { .. }
                            | Index { .. }
                            | Intrinsic { .. }
                            | ReadProbe { .. }
                            | Contract { .. }
                    ) {
                        return Err(format!("Unsupported statement in contract {name}"));
                    }
                    let line = location(files, &item.loc)?;
                    inner.item(&item.operation, modules, &mut region, &line, files)?;
                }
                if region.is_empty() {
                    return Err(format!("Empty contract {name}"));
                }
                for line in region.lines() {
                    writeln!(out, "  {line}").unwrap()
                }
                reference = false;
                name.clone()
            }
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
                Action::Layer { name, body } => {
                    writeln!(out, "{pad}layerblock {}:{loc}", ident(name)?).unwrap();
                    self.statements(body, depth + 2, out, files)?;
                }
                Action::Define { dst, src } => writeln!(
                    out,
                    "{pad}define {} = {}{loc}",
                    self.sink(*dst)?,
                    self.source(*src)?
                )
                .unwrap(),
                Action::Attach { args } => {
                    if args.len() < 2 {
                        return Err("attach needs at least two operands".into());
                    }
                    let pins = args
                        .iter()
                        .map(|id| self.sink(*id))
                        .collect::<Result<Vec<_>>>()?;
                    writeln!(out, "{pad}attach({}){loc}", pins.join(", ")).unwrap();
                }
                Action::Force {
                    probe,
                    clock,
                    enable,
                    ..
                }
                | Action::Release {
                    probe,
                    clock,
                    enable,
                } => {
                    let (tag, suffix) = match &s.action {
                        Action::Force { value, .. } => {
                            ("force", format!(", {}", self.source(*value)?))
                        }
                        _ => ("release", String::new()),
                    };
                    let pin = self.source(*probe)?;
                    match (clock, enable) {
                        (None, None) => writeln!(out, "{pad}{tag}_initial({pin}{suffix}){loc}"),
                        (Some(clk), Some(en)) => writeln!(
                            out,
                            "{pad}{tag}({}, {}, {pin}{suffix}){loc}",
                            self.source(*clk)?,
                            self.source(*en)?
                        ),
                        _ => return Err(format!("{tag} needs both clock and enable")),
                    }
                    .unwrap();
                }
                Action::Verify {
                    kind,
                    name,
                    clock,
                    enable,
                    predicate,
                    message,
                    args,
                    code,
                } => {
                    let clk = self.source(*clock)?;
                    let en = self.source(*enable)?;
                    let name = ident(name)?;
                    let text = quoted(message)?;
                    let line = match kind {
                        Check::Assert | Check::Assume | Check::Cover
                            if args.is_empty() && *code == 0 =>
                        {
                            let pred =
                                self.source(predicate.ok_or("Missing verification predicate")?)?;
                            let tag = match kind {
                                Check::Assert => "assert",
                                Check::Assume => "assume",
                                _ => "cover",
                            };
                            format!("{tag}({clk}, {pred}, {en}, {text})")
                        }
                        Check::Stop
                            if predicate.is_none() && args.is_empty() && message.is_empty() =>
                        {
                            format!("stop({clk}, {en}, {code})")
                        }
                        Check::Printf if predicate.is_none() && *code == 0 => {
                            let mut format = format!("printf({clk}, {en}, {text}");
                            for arg in args {
                                write!(format, ", {}", self.source(*arg)?).unwrap();
                            }
                            format.push(')');
                            format
                        }
                        _ => return Err(format!("Invalid verification arguments for {kind:?}")),
                    };
                    writeln!(out, "{pad}{line} : {name}{loc}").unwrap()
                }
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
        let public = if self.external.is_some() {
            if self.name == top {
                return Err("An external module cannot be the top".into());
            }
            "ext"
        } else if self.name == top {
            "public "
        } else {
            ""
        };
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
                .item(&item.operation, modules, target, &loc, files)
                .map_err(|e| format!("value {id}{loc}: {e}"))?;
        }
        if let Some(external) = &self.external {
            if !body.is_empty()
                || self.items.iter().any(|i| {
                    !matches!(
                        i.operation,
                        Operation::Input { .. } | Operation::Output { .. }
                    )
                })
                || !self.body.is_empty()
                || !self.objects.is_empty()
            {
                return Err("External modules can only declare ports".into());
            }
            out.push_str(&ports);
            writeln!(out, "    defname = {}", ident(&external.defname)?).unwrap();
            for (key, value) in &external.parameters {
                writeln!(out, "    parameter {} = {}", ident(key)?, value.render()?).unwrap();
            }
            return Ok(());
        }
        for object in &self.objects {
            scope.declare(&object.name)?;
            scope.declare(&format!("_circt_object_{}", object.name))?;
            object.emit(&mut ports, &mut body)?;
        }
        out.push_str(&ports);
        scope.emit_banks(out)?;
        out.push_str(&body);
        scope.connect_banks(out)?;
        scope.statements(&self.body, 4, out, files)
    }
}
