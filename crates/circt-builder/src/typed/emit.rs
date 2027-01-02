mod inline;
mod memory;
use super::*;
use std::fmt::Write;

// Selector chains remain references, including when they are connection sinks.
// Shared results are materialized once, with a collision-safe symbol.
#[derive(Clone, Copy)]
enum Flow {
    Input,
    Output,
    Duplex,
}

impl Flow {
    fn flip(self) -> Self {
        match self {
            Self::Input => Self::Output,
            Self::Output => Self::Input,
            Self::Duplex => Self::Duplex,
        }
    }
}

#[derive(Clone)]
struct Value<'a> {
    text: String,
    reference: bool,
    flow: Flow,
    ty: Option<&'a Type>,
}

#[derive(Default)]
struct Scope<'a> {
    values: Vec<Value<'a>>,
    names: HashSet<String>,
    reserved: HashSet<String>,
    uses: inline::Uses,
    banks: indexmap::IndexMap<Id, memory::Bank<'a>>,
    access: HashMap<Id, MemoryAccess>,
    domains: HashSet<String>,
    associations: IndexMap<Id, Vec<String>>,
    split_inputs: IndexMap<String, String>,
}

impl<'a> Scope<'a> {
    fn get(&self, id: Id) -> Result<&Value<'a>> {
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

    // Only writes go to the next-state wire. Reads, guards and dynamic
    // array indices must continue to see the pre-edge register value.
    fn write_target(&self, id: Id) -> Result<std::borrow::Cow<'_, str>> {
        let original = self.sink(id)?;
        let value = self.get(id)?;
        // A bulk connection may contain reversed leaves. FIRRTL checks
        // mixed aggregate flows after expanding the connection.
        if matches!(value.flow, Flow::Input)
            && !matches!(value.ty, Some(Type::Bundle { .. } | Type::Vec { .. }))
        {
            return Err(format!("Cannot drive input or child output {original}"));
        }
        let end = original.find(['.', '[']).unwrap_or(original.len());
        if let Some(next) = self.split_inputs.get(&original[..end]) {
            return Ok(format!("{next}{}", &original[end..]).into());
        }
        Ok(original.into())
    }

    fn split_register(&mut self, op: &Operation, out: &mut String, loc: &str) -> Result<String> {
        let Operation::Reg {
            name,
            r#type,
            clock,
            reset,
            init,
            preset: Some(words),
        } = op
        else {
            unreachable!();
        };
        let ty = r#type.render()?;
        let next = format!("_circt_next_{name}");
        self.declare(name)?;
        self.declare(&next)?;
        writeln!(out,"    wire {name}: {ty}{loc}\n    wire {next}: {ty}{loc}\n    connect {next}, {name}{loc}").unwrap();
        for cell in presets::cells(name, r#type, words)? {
            self.declare(&cell.name)?;
            let (key, field, clk, ty) = (
                &cell.name,
                &cell.selector,
                self.source(*clock)?,
                cell.ty.render()?,
            );
            match (reset, init) {
                (None, None) => writeln!(out, "    reg {key}: {ty}, {clk}{loc}"),
                (Some(r), Some(i)) => writeln!(
                    out,
                    "    regreset {key}: {ty}, {clk}, {}, {}{field}{loc}",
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
            writeln!(
                out,
                "    connect {name}{field}, {key}{loc}\n    connect {key}, {next}{field}{loc}"
            )
            .unwrap();
        }
        self.split_inputs.insert(name.clone(), next);
        Ok(name.clone())
    }

    fn declare(&mut self, name: &str) -> Result<()> {
        if !self.names.insert(ident(name)?.to_string()) {
            return Err(format!("Duplicate hardware declaration {name}"));
        }
        Ok(())
    }

    fn temporary(&mut self) -> String {
        let mut symbol = format!("_circt_{}", self.values.len());
        while self.reserved.contains(&symbol) || !self.names.insert(symbol.clone()) {
            symbol.push('_');
        }
        symbol
    }

    fn primitive(
        &mut self,
        name: &str,
        args: &[Id],
        params: &[u32],
        signed: bool,
    ) -> Result<String> {
        let arity = match name {
            "asUInt" | "asSInt" | "asClock" | "asAsyncReset" | "cvt" | "neg" | "not" | "andr"
            | "orr" | "xorr" => (1, 0),
            "pad" | "tail" | "head" | "shl" | "shr" => (1, 1),
            "bits" => (1, 2),
            "add" | "sub" | "add_wrap" | "sub_wrap" | "mul" | "div" | "rem" | "lt" | "leq"
            | "gt" | "geq" | "eq" | "neq" | "and" | "or" | "xor" | "cat" | "dshl" | "dshlw"
            | "dshr" => (2, 0),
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
        let mut operands = String::new();
        for (i, &id) in args.iter().enumerate() {
            if i != 0 {
                operands.push_str(", ");
            }
            operands.push_str(self.source(id)?);
            // Retaining every intermediate of a long chain would keep
            // hundreds of bytes per operation live until module end.
            if self.uses.single(id) && !self.values[id].reference {
                self.values[id].text = String::new();
            }
        }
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
        op: &'a Operation,
        modules: &HashSet<String>,
        interfaces: &'a IndexMap<String, Type>,
        out: &mut String,
        loc: &str,
        files: &mut IndexSet<String>,
    ) -> Result<()> {
        use Operation::*;
        let mut reference = true;
        let mut flow = Flow::Duplex;
        let mut ty = None;
        let text = match op {
            Choice {
                name,
                module,
                option,
                choices,
            } => {
                self.declare(name)?;
                ty = interfaces.get(module);
                flow = Flow::Input;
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
                let symbol = self.temporary();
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
                    let symbol = self.temporary();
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
                    reserved: inline::reserved(items),
                    ..Scope::default()
                };
                inner.values.push(Value {
                    text: name.clone(),
                    reference: false,
                    flow: Flow::Duplex,
                    ty: None,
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
                    inner.item(
                        &item.operation,
                        modules,
                        interfaces,
                        &mut region,
                        &line,
                        files,
                    )?;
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
            DomainCast { arg, domains } => {
                reference = false;
                if domains.is_empty() || domains.iter().any(|d| !self.domains.contains(d)) {
                    return Err(format!("Expected declared domains, got {domains:?}"));
                }
                let symbol = self.temporary();
                writeln!(
                    out,
                    "    node {symbol} = unsafe_domain_cast({}, {}){loc}",
                    self.source(*arg)?,
                    domains.join(", ")
                )
                .unwrap();
                symbol
            }
            Memory { .. } | Read { .. } | Write { .. } => {
                reference = false;
                self.memory_item(op, out, loc)?
            }
            Input { name, r#type } | Output { name, r#type } | Wire { name, r#type } => {
                self.declare(name)?;
                ty = Some(r#type);
                flow = match op {
                    Input { .. } => Flow::Input,
                    Output { .. } => Flow::Output,
                    _ => Flow::Duplex,
                };
                let kind = match op {
                    Input { .. } => "input",
                    Output { .. } => "output",
                    _ => "wire",
                };
                let association = self
                    .associations
                    .get(&self.values.len())
                    .map(|domains| format!(" domains [{}]", domains.join(", ")))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "    {kind} {name}: {}{association}{loc}",
                    r#type.render()?
                )
                .unwrap();
                name.clone()
            }
            Reg {
                r#type: Type::Bundle { .. } | Type::Vec { .. },
                preset: Some(_),
                ..
            } => {
                if let Reg { r#type, .. } = op {
                    ty = Some(r#type);
                }
                self.split_register(op, out, loc)?
            }
            Reg {
                name,
                r#type,
                clock,
                reset,
                init,
                ..
            } => {
                self.declare(name)?;
                ty = Some(r#type);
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
            Instance {
                name,
                module,
                parameters,
            } => {
                self.declare(name)?;
                if !parameters.is_empty() {
                    return Err(format!(
                        "Fixed parameter checks require an imported instance: {name}"
                    ));
                }
                ty = interfaces.get(module);
                flow = Flow::Input;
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
                flow = base.flow;
                if let Some(base_ty) = base.ty {
                    let Type::Bundle { fields } = base_ty else {
                        return Err(format!("Expected a bundle for {}.{name}", base.text));
                    };
                    let field = fields
                        .iter()
                        .find(|field| field.name == *name)
                        .ok_or_else(|| format!("Unknown field {}.{name}", base.text))?;
                    ty = Some(&field.ty);
                    if field.flip {
                        flow = flow.flip();
                    }
                }
                format!("{}.{}", base.text, field_name(name)?)
            }
            At { arg, .. } | Index { arg, .. } => {
                let base = self.get(*arg)?;
                reference = base.reference;
                flow = base.flow;
                if let Some(base_ty) = base.ty {
                    let Type::Vec { length, element } = base_ty else {
                        return Err(format!("Expected a vector for {}", base.text));
                    };
                    if matches!(op, At { index, .. } if index >= length) {
                        return Err(format!("Out-of-range vector index on {}", base.text));
                    }
                    ty = Some(element);
                }
                match op {
                    At { index, .. } => format!("{}[{index}]", base.text),
                    Index { by, .. } => format!("{}[{}]", base.text, self.source(*by)?),
                    _ => unreachable!(),
                }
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
                reference = false;
                let rhs = self.primitive(name, args, params, *signed)?;
                if loc.is_empty()
                    && rhs.len() <= inline::MAX_BYTES
                    && self.uses.single(self.values.len())
                {
                    rhs
                } else {
                    let symbol = self.temporary();
                    writeln!(out, "    node {symbol} = {rhs}{loc}").unwrap();
                    symbol
                }
            }
        };
        self.values.push(Value {
            text,
            reference,
            flow,
            ty,
        });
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
                    file,
                    file_args,
                    args,
                    code,
                } => {
                    let clk = self.source(*clock)?;
                    let en = self.source(*enable)?;
                    let name = ident(name)?;
                    let text = quoted(message)?;
                    let destination = match file {
                        None if file_args.is_empty() => None,
                        Some(path)
                            if !path.is_empty() && matches!(kind, Check::Printf | Check::Flush) =>
                        {
                            let mut dest = quoted(path)?;
                            for arg in file_args {
                                write!(dest, ", {}", self.source(*arg)?).unwrap();
                            }
                            Some(dest)
                        }
                        _ => return Err(format!("Invalid file destination for {name}")),
                    };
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
                            let mut format = match destination {
                                Some(dest) => format!("fprintf({clk}, {en}, {dest}, {text}"),
                                None => format!("printf({clk}, {en}, {text}"),
                            };
                            for arg in args {
                                write!(format, ", {}", self.source(*arg)?).unwrap();
                            }
                            format.push(')');
                            format
                        }
                        Check::Flush
                            if predicate.is_none()
                                && args.is_empty()
                                && message.is_empty()
                                && *code == 0 =>
                        {
                            let target = destination.map(|s| format!(", {s}")).unwrap_or_default();
                            writeln!(out, "{pad}fflush({clk}, {en}{target}){loc}").unwrap();
                            continue;
                        }
                        _ => return Err(format!("Invalid verification arguments for {kind:?}")),
                    };
                    writeln!(out, "{pad}{line} : {name}{loc}").unwrap()
                }
                Action::Connect { dst, src } => writeln!(
                    out,
                    "{pad}connect {}, {}{loc}",
                    self.write_target(*dst)?,
                    self.source(*src)?
                )
                .unwrap(),
                Action::Invalidate { dst } => {
                    writeln!(out, "{pad}invalidate {}{loc}", self.write_target(*dst)?).unwrap()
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
        interfaces: &IndexMap<String, Type>,
        out: &mut String,
        files: &mut IndexSet<String>,
        access: HashMap<Id, MemoryAccess>,
    ) -> Result<()> {
        let public = if self.external.is_some() {
            if self.name == top || self.public {
                return Err("An external module cannot be public or the top".into());
            }
            "ext"
        } else if self.name == top || self.public {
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
        let mut scope = Scope {
            values: Vec::with_capacity(self.items.len()),
            reserved: inline::reserved(&self.items),
            uses: inline::Uses::count(self),
            access,
            ..Scope::default()
        };
        let mut ports = String::new();
        let mut body = String::new();
        // FIRRTL requires a port's domain to be in scope when the port
        // is parsed. Define a Domain output before any associated data
        // ports, then drive it with the module's concrete domain instance.
        // Domain outputs disappear during inference, before HW projection.
        for domain in &self.domains {
            scope.declare(&domain.name)?;
            scope.domains.insert(domain.name.clone());
            body.push_str(&domain.instance()?);
            let alias = format!("_circt_domain_{}", domain.name);
            let mut port_used = false;
            for &id in &domain.signals {
                let binding = match self.items.get(id).map(|item| &item.operation) {
                    Some(Operation::Input { .. } | Operation::Output { .. }) => {
                        if !port_used {
                            port_used = true;
                            scope.declare(&alias)?;
                            writeln!(ports, "    output {alias}: Domain of {}", domain.class_name)
                                .unwrap();
                            writeln!(body, "    domain_define {alias} = {}", domain.name).unwrap();
                        }
                        &alias
                    }
                    Some(Operation::Wire { .. }) => &domain.name,
                    _ => return Err(format!("Domain association {id} is not a port or wire")),
                };
                scope
                    .associations
                    .entry(id)
                    .or_default()
                    .push(binding.clone());
            }
        }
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
                .item(&item.operation, modules, interfaces, target, &loc, files)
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
                || !self.property_assertions.is_empty()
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
        for assertion in &self.property_assertions {
            assertion.emit(&mut body, files)?;
        }
        out.push_str(&ports);
        scope.emit_banks(out)?;
        out.push_str(&body);
        scope.connect_banks(out)?;
        scope.statements(&self.body, 4, out, files)
    }
}
