//! Match Slang's elaborated graph to Moore specializations. Reusability is
//! proven from declaration and use sites, never inferred from equal widths.
use super::*;
use regex::Regex;
use std::sync::OnceLock;

pub struct Child {
    pub symbol: Node,
    pub ident: String,
    pub module: String,
}

pub struct Config {
    pub body: usize,
    pub params: Vec<Node>,
    pub values: Map<String, Value>,
    pub defaults: Map<String, Value>,
    pub words: HashMap<Node, String>,
    pub reason: Option<Value>,
    pub data: HashSet<String>,
    pub children: Vec<Child>,
    pub checked: HashSet<Node>,
}

impl Config {
    pub fn reusable(&self) -> bool {
        !self.words.is_empty()
    }
    pub fn bits(&self, body: &Body, symbol: Node) -> Width {
        self.words
            .get(&symbol)
            .map_or(Width::Fixed(body[symbol].bits), |s| Width::Param(s.clone()))
    }

    fn fixed(&mut self, code: &str, at: &Fact) -> Result<()> {
        let value =
            json!({"code":code,"source":at.position.0,"line":at.position.1,"column":at.position.2});
        self.reason = Some(value);
        Ok(())
    }

    fn classify(&mut self, body: &Body, configs: &Configs) -> Result<()> {
        if self.params.is_empty() {
            return Ok(());
        }
        for child in &self.children {
            if !self.forwards(body, child, &configs[&child.module]) {
                return self.fixed("child_instance", &body[child.symbol]);
            }
        }
        for &sym in &body.symbols {
            let f = &body[sym];
            match f.kind() {
                "ProceduralBlock" if !self.children.is_empty() => {
                    return self.fixed("child_instance", &body[self.children[0].symbol])
                }
                "GenerateBlock" | "GenerateBlockArray" => return self.fixed("generate", f),
                "Subroutine" => return self.fixed("subroutine", f),
                _ => (),
            }
        }

        let mut defaults = Map::new();
        for &id in &self.params {
            let p = &body[id];
            if p.fields["default"].is_null() {
                return self.fixed("missing_default", p);
            }
            let text = p.text("default").replace('_', "");
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return self.fixed("nondecimal_default", p);
            }
            defaults.insert(identifier(p.name())?, number(&text)?);
        }
        let mut words = HashMap::new();
        for &sym in &body.symbols {
            if body[sym].is_data() {
                if let Some(reason) = body.dimension_issue(sym, &defaults, &mut words) {
                    return self.fixed(reason, &body[sym]);
                }
            }
        }
        if words.is_empty() {
            return self.fixed("no_width_parameter", &body[self.params[0]]);
        }
        for &node in &body.traversal {
            let f = &body[node];
            match f.kind() {
                "VariableDeclaration" => {
                    let sym = f.id("symbol");
                    if let Some(reason) = body.dimension_issue(sym, &defaults, &mut words) {
                        return self.fixed(reason, &body[sym]);
                    }
                }
                "Case" => {
                    let labels = f
                        .list("items")
                        .iter()
                        .flat_map(|item| item[0].as_array().into_iter().flatten().map(index));
                    for root in std::iter::once(f.id("expr")).chain(labels) {
                        for n in body.walk(root) {
                            let part = &body[n];
                            if part.kind == "NamedValue"
                                && (words.contains_key(&part.id("symbol"))
                                    || self.params.contains(&part.id("symbol")))
                                || part.kind == "Conversion"
                                    && !part.flag("implicit")
                                    && matches!(part.cast_width(&defaults), Some(Width::Param(_)))
                            {
                                return self.fixed("case_width", part);
                            }
                        }
                    }
                }
                "ElementSelect" => return self.fixed("bit_select", f),
                "ForLoop" => return self.fixed("loop", f),
                "GenerateBlock" | "GenerateBlockArray" => return self.fixed("generate", f),
                "Call" if !f.sign_cast() => return self.fixed("function_call", f),
                "Conversion" if !f.flag("implicit") && f.cast_width(&defaults).is_none() => {
                    return self.fixed("derived_cast_width", f)
                }
                "RangeSelect" if !body.whole_vector(node) => return self.fixed("part_select", f),
                "Replication" => {
                    let count = &body[f.id("count")];
                    if count.kind != "NamedValue"
                        || !self.params.contains(&count.id("symbol"))
                        || body[f.id("concat")].bits != 1
                    {
                        return self.fixed("replication", f);
                    }
                }
                "Concatenation" => {
                    for n in body.walk(node) {
                        let part = &body[n];
                        if part.kind == "NamedValue" && words.contains_key(&part.id("symbol")) {
                            return self.fixed("variable_width_concat", part);
                        }
                    }
                }
                "Parameter" if f.flag("local") => return self.fixed("local_parameter", f),
                _ => (),
            }
        }

        // A narrow or packed parameter can truncate an override. Untyped
        // decimal parameters inherit signedness from the overriding expression.
        for &id in &self.params {
            let p = &body[id];
            if !p.fields["implicit_sign"].is_null() && p.text("implicit_dimensions").is_empty() {
                let signed = p.text("implicit_sign") != "UnsignedKeyword";
                if (p.bits != 32 || p.signed != signed) && self.data.contains(p.name()) {
                    return self.fixed("typed_parameter", p);
                }
            } else if !p.flag("predefined") || p.bits < 32 {
                return self.fixed("typed_parameter", p);
            }
        }
        self.defaults = defaults;
        self.words = words;
        Ok(())
    }

    fn forwards(&self, body: &Body, child: &Child, config: &Config) -> bool {
        let sym = &body[child.symbol];
        if !config.reusable()
            || !config.children.is_empty()
            || !sym.list("array").is_empty()
            || sym.text("definition") == body.definition
            || self.params.len() != 1
            || config.params.len() != 1
        {
            return false;
        }
        let parent = &body[self.params[0]];
        let Some(formal) = sym
            .ids("parameters")
            .map(|x| &body[x])
            .find(|f| !f.flag("local"))
        else {
            return false;
        };
        let actual = &body[formal.id("initializer")];
        if !formal.flag("overridden")
            || actual.kind != "NamedValue"
            || actual.id("symbol") != self.params[0]
            || !parent.text("type_syntax").is_empty()
            || !formal.text("type_syntax").is_empty()
        {
            return false;
        }
        let mut word = false;
        for link in sym.list("connections") {
            let port = &body[index(&link[0])];
            let mut expr = &body[index(&link[1])];
            if port.text("direction") == "Out" {
                if expr.kind != "Assignment" || body[expr.id("right")].kind != "EmptyArgument" {
                    return false;
                }
                expr = &body[expr.id("left")];
            }
            if body.is_whole(expr) {
                expr = &body[expr.id("value")]
            }
            let source = expr.id("symbol");
            if expr.kind != "NamedValue"
                || !body.symbols.contains(&source)
                || !body[source].is_data()
                || expr.bits != port.bits
                || expr.signed != port.signed
            {
                return false;
            }
            let dims = (
                body.dimensions(source),
                body.dimensions(port.id("internal")),
            );
            if dims
                == (
                    Some(format!("[{}-1:0]", parent.name())),
                    Some(format!("[{}-1:0]", formal.name())),
                )
            {
                word = true;
            } else if dims != (Some(String::new()), Some(String::new())) || port.bits != 1 {
                return false;
            }
        }
        word
    }

    fn data_parameters(&self, body: &Body, configs: &Configs) -> HashSet<String> {
        let mut used = HashSet::new();
        let mut stack = body.symbols.clone();
        let mut seen = HashSet::new();
        for child in &self.children {
            let sym = &body[child.symbol];
            for link in sym.list("connections") {
                stack.push(index(&link[1]))
            }
            for id in sym.ids("parameters") {
                let p = &body[id];
                if p.flag("overridden") && configs[&child.module].data.contains(p.name()) {
                    stack.push(p.id("initializer"))
                }
            }
        }
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let n = &body[id];
            match n.kind() {
                "Instance" => continue,
                "Replication" if body[n.id("count")].kind == "NamedValue" => {
                    stack.push(n.id("concat"));
                    continue;
                }
                "RangeSelect" if body.whole_vector(id) => {
                    stack.push(n.id("value"));
                    continue;
                }
                "NamedValue" if self.params.contains(&n.id("symbol")) => {
                    used.insert(body[n.id("symbol")].name().into());
                }
                _ => (),
            }
            stack.extend(&n.children);
        }
        used
    }
}

impl Fact {
    pub fn cast_width(&self, parameters: &Map<String, Value>) -> Option<Width> {
        // Slang may discard a nested size cast whose truncation only matters
        // at another parameter value. Do not promise a reusable template then.
        if matches!(
            self.text("inner_kind"),
            "CastExpression" | "SignedCastExpression"
        ) && !self.flag("inner_matches")
        {
            return None;
        }
        match self.text("cast") {
            "SignedCastExpression" => Some(Width::Fixed(self.bits)),
            "CastExpression" => {
                let key = self.text("size_identifier");
                if parameters.contains_key(key) {
                    Some(Width::Param(key.into()))
                } else if matches!(
                    self.text("size_kind"),
                    "IntegerLiteralExpression" | "IntegerVectorExpression"
                ) || self.flag("size_integer") && self.text("size_dimensions").is_empty()
                {
                    Some(Width::Fixed(self.bits))
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

fn symbolic_dimension(s: &str) -> Option<&str> {
    let name = s.strip_prefix('[')?.strip_suffix("-1:0]")?;
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Some(name)
    } else {
        None
    }
}

fn compact(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

impl Body {
    fn dimensions(&self, sym: Node) -> Option<String> {
        let n = &self[sym];
        if n.ids("aliases").any(|id| !self.symbols.contains(&id)) {
            return None;
        }
        n.fields["dimensions"].as_str().map(compact)
    }

    fn dimension_issue(
        &self,
        sym: Node,
        defaults: &Map<String, Value>,
        words: &mut HashMap<Node, String>,
    ) -> Option<&'static str> {
        static SIMPLE: OnceLock<Regex> = OnceLock::new();
        if self[sym].flag("unpacked") {
            return Some("unpacked_array");
        }
        let Some(dims) = self.dimensions(sym) else {
            return Some("named_type");
        };
        if dims.is_empty()
            || SIMPLE
                .get_or_init(|| Regex::new(r"^\[\d+:\d+\]$").unwrap())
                .is_match(&dims)
        {
            return None;
        }
        let Some(name) = symbolic_dimension(&dims).filter(|name| defaults.contains_key(*name))
        else {
            return Some("derived_dimension");
        };
        words.insert(sym, name.into());
        None
    }

    fn is_whole(&self, n: &Fact) -> bool {
        if n.kind != "RangeSelect" || n.text("selection") != "Simple" {
            return false;
        }
        let base = &self[n.id("value")];
        if base.kind != "NamedValue" {
            return false;
        }
        let slice = compact(&format!(
            "[{}:{}]",
            n.text("left_text"),
            n.text("right_text")
        ));
        symbolic_dimension(&slice).is_some()
            && self.dimensions(base.id("symbol")).as_deref() == Some(&slice)
    }

    pub fn whole_vector(&self, node: Node) -> bool {
        self.is_whole(&self[node])
    }
}

pub fn identifier(value: &str) -> Result<String> {
    let mut bytes = value.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
    {
        return Err(format!("Unsupported identifier '{value}'"));
    }
    Ok(value.into())
}

pub fn normalize(path: &str) -> String {
    static ARRAY: OnceLock<Regex> = OnceLock::new();
    ARRAY
        .get_or_init(|| Regex::new(r"\[(\d+)\]").unwrap())
        .replace_all(path, "_$1")
        .into_owned()
}

pub fn build(input: &Input, design: &Design, moore: &Modules) -> Result<(Configs, Vec<String>)> {
    let mut configs = Configs::new();
    let mut order = vec![];
    discover(
        input,
        design,
        moore,
        &input.top,
        0,
        &mut configs,
        &mut order,
    )?;
    Ok((configs, order))
}

fn discover(
    input: &Input,
    design: &Design,
    moore: &Modules,
    name: &str,
    idx: usize,
    configs: &mut Configs,
    order: &mut Vec<String>,
) -> Result<()> {
    let module = moore
        .get(name)
        .ok_or_else(|| format!("No Moore module for {name}"))?;
    let body = design
        .bodies
        .get(idx)
        .ok_or("Missing Slang instance body")?;
    identifier(name)?;
    if order.iter().any(|n| n == name) {
        return Err(format!("Recursive instance of Moore module {name}"));
    }
    order.push(name.into());
    let params: Vec<_> = body
        .parameters
        .iter()
        .copied()
        .filter(|&p| !body[p].flag("local"))
        .collect();
    let mut checked = HashSet::new();
    if name == input.top {
        for &id in &params {
            if input.parameters.contains_key(body[id].name()) {
                checked.insert(id);
            }
        }
    }
    body.check_generate(&input.root, &mut checked)?;
    for &sym in &body.symbols {
        if body[sym].kind == "Parameter" {
            body.check_constant(sym, &mut checked)?;
        }
    }
    let mut values = Map::new();
    for &id in &params {
        let p = &body[id];
        values.insert(p.name().into(), number(p.text("value"))?);
    }
    if module.ports.len() != body.ports.len() {
        return Err(body
            .position
            .error("Slang and Moore disagree on the module interface"));
    }
    for port in &module.ports {
        let pin = body
            .ports
            .iter()
            .map(|&x| &body[x])
            .find(|p| p.name() == port.name);
        if !pin.is_some_and(|p| {
            Some(p.bits) == port.width && p.text("direction").eq_ignore_ascii_case(&port.direction)
        }) {
            return Err(body
                .position
                .error(format!("Slang and Moore disagree on port {}", port.name)));
        }
    }
    let mut unmatched: IndexMap<_, _> = module
        .instances
        .iter()
        .map(|i| (i.name.as_str(), i.module.as_str()))
        .collect();
    let mut children = vec![];
    let prefix = format!("{}.", body.path);
    for &symbol in &body.symbols {
        let sym = &body[symbol];
        if sym.kind != "Instance" {
            continue;
        }
        let path = sym
            .text("path")
            .strip_prefix(&prefix)
            .ok_or("Invalid Slang child path")?;
        let ident = normalize(path);
        let child = unmatched
            .shift_remove(ident.as_str())
            .ok_or_else(|| sym.error(format!("No Moore instance for {path}")))?;
        if let Some(old) = configs.get(child) {
            // Moore may share a specialization across actuals with different
            // inherited types. Check each actual, including folded constants.
            let old_body = &design.bodies[old.body];
            for id in sym.ids("parameters") {
                body.check_constant(id, &mut checked)?;
                let p = &body[id];
                let previous = old
                    .params
                    .iter()
                    .map(|&x| &old_body[x])
                    .find(|x| x.name() == p.name());
                if let Some(formal) = previous {
                    if (formal.bits != p.bits || formal.signed != p.signed)
                        && old.data.contains(p.name())
                    {
                        return Err(sym.error(format!("Conflicting types for {child}.{} in a shared Moore module. Use an explicitly typed parameter.",p.name())));
                    }
                }
            }
        } else {
            discover(input, design, moore, child, sym.id("body"), configs, order)?;
        }
        children.push(Child {
            symbol,
            ident,
            module: child.into(),
        });
    }
    if let Some((missing, _)) = unmatched.first() {
        return Err(body
            .position
            .error(format!("Missing Slang instance {missing}")));
    }
    let mut config = Config {
        body: idx,
        params,
        values,
        defaults: Map::new(),
        words: HashMap::new(),
        reason: None,
        data: HashSet::new(),
        children,
        checked,
    };
    config.data = config.data_parameters(body, configs);
    config.classify(body, configs)?;
    configs.insert(name.into(), config);
    Ok(())
}
