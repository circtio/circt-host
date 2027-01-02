//! Optional CIRCT services. Keep identifiers and typed metadata separate
//! from user-supplied SystemVerilog file contents.
use super::*;
use std::fmt::Write;

// Arbitrary-precision JSON preserves decimals as Number tokens. Serde's
// buffered tagged and untagged enums must decode those tokens as numbers
// before a recursive map variant can mistake them for user properties.
pub(super) fn real<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<f64, D::Error> {
    let n = serde_json::Number::deserialize(input)?;
    if !n.is_f64() && !n.is_i64() && !n.is_u64() {
        return Err(serde::de::Error::custom(
            "Use a decimal string for a wide integer",
        ));
    }
    n.as_f64()
        .ok_or_else(|| serde::de::Error::custom("Expected a finite decimal number"))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Parameter {
    Integer(i64),
    Unsigned(u64),
    Real(#[serde(deserialize_with = "real")] f64),
    Text(String),
    Wide { integer: String },
    Raw { raw: String },
}

impl Parameter {
    pub(super) fn render(&self) -> Result<String> {
        Ok(match self {
            Self::Integer(n) => n.to_string(),
            Self::Unsigned(n) => n.to_string(),
            Self::Real(n) if n.is_finite() => format!("{n:?}"),
            Self::Real(_) => return Err("Non-finite parameter".into()),
            Self::Text(s) => quoted(s)?,
            Self::Wide { integer } => {
                let digits = integer.strip_prefix('-').unwrap_or(integer);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("Invalid decimal parameter".into());
                }
                integer.clone()
            }
            Self::Raw { raw } => {
                if raw.is_empty() || raw.chars().any(char::is_control) {
                    return Err("Expected a single-line raw parameter".into());
                }
                format!("'{}'", raw.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct External {
    pub defname: String,
    pub inline: Option<String>,
    #[serde(default)]
    pub parameters: IndexMap<String, Parameter>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Annotation {
    /// Permit checked level-sensitive feedback at this named destination.
    Latch {
        signal: String,
    },
    DontTouch {
        signal: String,
    },
    Inline,
    Flatten,
    NoDedup,
    DedupGroup {
        group: String,
    },
    Attribute {
        signal: String,
        value: String,
    },
    /// A binding already specialized by the generator. Restore it on the
    /// HW module and all instances after lowering.
    Parameter {
        name: String,
        value: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerStyle {
    Inline,
    Bind,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layer {
    pub name: String,
    pub style: LayerStyle,
}

pub(super) fn layer_name(s: &str) -> Result<&str> {
    for part in s.split('.') {
        ident(part)?;
    }
    Ok(s)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Domain {
    pub name: String,
    #[serde(rename = "class")]
    pub class_name: String,
    pub fields: IndexMap<String, Property>,
    pub signals: Vec<Id>,
}

impl Domain {
    fn declaration(&self) -> Result<String> {
        let mut out = format!("  domain {}:\n", ident(&self.class_name)?);
        for (field, property) in &self.fields {
            if !matches!(
                property,
                Property::String { .. } | Property::Bool { .. } | Property::Integer { .. }
            ) {
                return Err(format!("Invalid domain field {field}"));
            }
            writeln!(out, "    {}: {}", ident(field)?, property.ty()?).unwrap();
        }
        Ok(out)
    }

    pub(super) fn instance(&self) -> Result<String> {
        let fields = self
            .fields
            .values()
            .map(Property::value)
            .collect::<Result<Vec<_>>>()?;
        Ok(format!(
            "    domain {} of {}({})\n",
            ident(&self.name)?,
            ident(&self.class_name)?,
            fields.join(", ")
        ))
    }
}

/// Exact FIRRTL annotations accepted in an accumulated fragment header.
/// No client-provided pass names or arbitrary compiler metadata.
#[derive(Serialize, Deserialize)]
#[serde(tag = "class", deny_unknown_fields)]
pub(super) enum EmittedAnnotation {
    #[serde(rename = "firrtl.transforms.DontTouchAnnotation")]
    DontTouch { target: String },
    #[serde(rename = "firrtl.transforms.BlackBoxInlineAnno")]
    BlackBox {
        target: String,
        name: String,
        text: String,
    },
    #[serde(rename = "firrtl.passes.InlineAnnotation")]
    Inline { target: String },
    #[serde(rename = "firrtl.transforms.FlattenAnnotation")]
    Flatten { target: String },
    #[serde(rename = "firrtl.transforms.NoDedupAnnotation")]
    NoDedup { target: String },
    #[serde(rename = "firrtl.transforms.DedupGroupAnnotation")]
    DedupGroup { target: String, group: String },
    #[serde(rename = "firrtl.AttributeAnnotation")]
    Attribute { target: String, description: String },
}

impl EmittedAnnotation {
    pub(super) fn target(&self) -> &str {
        match self {
            Self::DontTouch { target }
            | Self::BlackBox { target, .. }
            | Self::Inline { target }
            | Self::Flatten { target }
            | Self::NoDedup { target }
            | Self::DedupGroup { target, .. }
            | Self::Attribute { target, .. } => target,
        }
    }

    pub(super) fn preserve(
        annotations: &mut Vec<Self>,
        target: &str,
        signal: &str,
        description: String,
    ) -> Result<()> {
        let target = format!("{target}>{}", ident(signal)?);
        annotations.push(Self::DontTouch {
            target: target.clone(),
        });
        annotations.push(Self::Attribute {
            target,
            description,
        });
        Ok(())
    }
}

impl Module {
    pub(super) fn emit_annotations(
        &self,
        top: &str,
        annotations: &mut Vec<EmittedAnnotation>,
        latches: &mut Vec<String>,
    ) -> Result<()> {
        use EmittedAnnotation as Attr;
        let target = format!("~{top}|{}", self.name);
        if let Some(external) = &self.external {
            ident(&external.defname)?;
            if let Some(text) = &external.inline {
                if text.trim().is_empty() || text.contains('\0') {
                    return Err("Empty or invalid inline RTL".into());
                }
                annotations.push(Attr::BlackBox {
                    target: target.clone(),
                    name: format!("{}.sv", self.name),
                    text: text.clone(),
                });
            }
        }
        // Parameterized RTL can leave an alternate implementation's bank
        // unconnected. Emit metadata only for storage with physical ports.
        let mut writable = std::collections::HashMap::new();
        for item in &self.items {
            match item.operation {
                Operation::Write { memory, .. } => {
                    writable.insert(memory, true);
                }
                Operation::Read { memory, .. } => {
                    writable.entry(memory).or_insert(false);
                }
                _ => (),
            }
        }
        for (id, item) in self.items.iter().enumerate() {
            match &item.operation {
                Operation::Reg {
                    name,
                    r#type,
                    preset: Some(data),
                    ..
                } => {
                    for cell in presets::cells(name, r#type, data)? {
                        cell.annotate(&target, annotations)?;
                    }
                }
                Operation::Memory {
                    name,
                    r#type,
                    depth,
                    initial: Some(words),
                    ..
                } => {
                    if words.len() != *depth as usize {
                        return Err(format!("Expected {depth} words for memory {name}"));
                    }
                    let Some(&written) = writable.get(&id) else {
                        for word in words {
                            r#type.literal(word)?;
                        }
                        continue;
                    };
                    if written {
                        let description = presets::image(r#type, words)?;
                        Attr::preserve(annotations, &target, name, description)?;
                    } else if *depth > 1 {
                        Attr::preserve(
                            annotations,
                            &target,
                            name,
                            format!("circt_rb_rom_v1_{name}"),
                        )?;
                    }
                }
                _ => (),
            }
        }
        let mut marked = HashSet::new();
        for annotation in &self.annotations {
            use Annotation::*;
            let entry = match annotation {
                Latch { signal } => {
                    let declared = self.items.iter().any(|item| {
                        matches!(&item.operation,
                            Operation::Output { name, .. } | Operation::Wire { name, .. }
                            if name == signal)
                    });
                    if self.external.is_some() || !declared || !marked.insert(signal) {
                        return Err(format!("Invalid or duplicate latch {}.{signal}", self.name));
                    }
                    latches.push(format!("{}.{signal}", self.name));
                    continue;
                }
                DontTouch { signal } => Attr::DontTouch {
                    target: format!("{target}>{}", ident(signal)?),
                },
                Inline => Attr::Inline {
                    target: target.clone(),
                },
                Flatten => Attr::Flatten {
                    target: target.clone(),
                },
                NoDedup => Attr::NoDedup {
                    target: target.clone(),
                },
                DedupGroup { group } => {
                    if group.is_empty() {
                        return Err("Missing dedup group".into());
                    }
                    Attr::DedupGroup {
                        target: target.clone(),
                        group: group.clone(),
                    }
                }
                Attribute { signal, value } => Attr::Attribute {
                    target: format!("{target}>{}", ident(signal)?),
                    description: value.clone(),
                },
                Parameter { name, value } => {
                    let integer = crate::common::integer(value)?;
                    let negative = integer.sign() == num_bigint::Sign::Minus;
                    let width = u32::try_from((integer.bits() + u64::from(negative)).max(1))
                        .map_err(|_| "FIRRTL parameter too wide")?;
                    let signed = if negative { "s" } else { "" };
                    let packed = crate::common::wrap(integer, width)?;
                    let description = format!(
                        "circt_rb_param_v1_{signed}{width}_{packed:x}_{}",
                        ident(name)?
                    );
                    Attr::Attribute {
                        target: target.clone(),
                        description,
                    }
                }
            };
            annotations.push(entry);
        }
        Ok(())
    }
}

pub(super) fn check_layers(
    stmts: &[Statement],
    layers: &IndexMap<&str, &LayerStyle>,
    parent: &str,
) -> Result<()> {
    for stmt in stmts {
        match &stmt.action {
            Action::Layer { name, body } => {
                let path = if parent.is_empty() {
                    name.clone()
                } else {
                    format!("{parent}.{name}")
                };
                if !layers.contains_key(path.as_str()) {
                    return Err(format!("Undeclared layer {path}"));
                }
                check_layers(body, layers, &path)?;
            }
            Action::When {
                then, otherwise, ..
            } => {
                check_layers(then, layers, parent)?;
                check_layers(otherwise, layers, parent)?;
            }
            _ => (),
        }
    }
    Ok(())
}

fn write_layers(
    out: &mut String,
    layers: &IndexMap<&str, &LayerStyle>,
    parent: &str,
    depth: usize,
) {
    let pad = " ".repeat(depth);
    for (path, style) in layers {
        let (owner, name) = path.rsplit_once('.').unwrap_or(("", path));
        if owner != parent {
            continue;
        }
        let tag = match style {
            LayerStyle::Inline => "inline",
            LayerStyle::Bind => "bind",
        };
        writeln!(out, "{pad}layer {name}, {tag}:").unwrap();
        write_layers(out, layers, path, depth + 2);
    }
}

impl Circuit {
    pub(super) fn preamble(
        &self,
        names: &HashSet<String>,
        annotations: &[EmittedAnnotation],
    ) -> Result<String> {
        let mut classes = IndexMap::new();
        let mut groups = IndexMap::new();
        let mut layers = IndexMap::new();
        for layer in &self.layers {
            let path = layer_name(&layer.name)?;
            if path.split('.').count() > 64 || layers.insert(path, &layer.style).is_some() {
                return Err(format!("Duplicate or over-nested layer {path}"));
            }
        }
        for name in layers.keys() {
            if let Some((parent, _)) = name.rsplit_once('.') {
                if !layers.contains_key(parent) {
                    return Err(format!("Unknown containing layer {parent}"));
                }
            }
        }
        for m in &self.modules {
            check_layers(&m.body, &layers, "")?;
            for domain in &m.domains {
                let class = &domain.class_name;
                let body = domain.declaration()?;
                if names.contains(class) || classes.get(class).is_some_and(|prev| prev != &body) {
                    return Err(format!("Conflicting domain kind {class}"));
                }
                classes.insert(class, body);
            }
            for object in &m.objects {
                let class = &object.class_name;
                let body = object.declaration()?;
                if names.contains(class) || classes.get(class).is_some_and(|prev| prev != &body) {
                    return Err(format!("Conflicting metadata class {class}"));
                }
                classes.insert(class, body);
            }
            for item in &m.items {
                if let Operation::Choice {
                    option, choices, ..
                } = &item.operation
                {
                    ident(option)?;
                    let keys: IndexSet<_> = choices.keys().collect();
                    if keys.is_empty() || groups.get(option).is_some_and(|prev| prev != &keys) {
                        return Err(format!("Conflicting or empty option {option}"));
                    }
                    groups.insert(option, keys);
                }
            }
        }
        let mut out = header(&self.top, annotations)?;
        write_layers(&mut out, &layers, "", 2);
        for (group, keys) in groups {
            writeln!(out, "  option {group}:").unwrap();
            for key in keys {
                writeln!(out, "    {}", ident(key)?).unwrap()
            }
        }
        for class in classes.values() {
            out.push_str(class)
        }
        Ok(out)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestMarker {
    pub kind: TestKind,
    pub name: String,
    #[serde(default)]
    pub params: std::collections::BTreeMap<String, TestParam>,
    pub loc: Option<Origin>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestKind {
    Simulation,
    Formal,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TestParam {
    Signed(i64),
    Unsigned(u64),
    Real(#[serde(deserialize_with = "real")] f64),
    Text(String),
    List(Vec<TestParam>),
    Map(std::collections::BTreeMap<String, TestParam>),
}

impl TestParam {
    fn render(&self) -> Result<String> {
        Ok(match self {
            Self::Signed(n) => n.to_string(),
            Self::Unsigned(n) => n.to_string(),
            Self::Real(n) if n.is_finite() => format!("{n:?}"),
            Self::Real(_) => return Err("Non-finite test parameter".into()),
            Self::Text(s) => quoted(s)?,
            Self::List(values) => {
                let parts = values
                    .iter()
                    .map(Self::render)
                    .collect::<Result<Vec<_>>>()?;
                format!("[{}]", parts.join(", "))
            }
            Self::Map(values) => {
                let mut parts = Vec::new();
                for (key, value) in values {
                    parts.push(format!("{} = {}", ident(key)?, value.render()?));
                }
                format!("{{{}}}", parts.join(", "))
            }
        })
    }
}

impl TestMarker {
    pub(super) fn emit(
        &self,
        module: &str,
        names: &mut HashSet<String>,
        out: &mut String,
        files: &mut IndexSet<String>,
    ) -> Result<()> {
        let kind = match self.kind {
            TestKind::Simulation => "simulation",
            TestKind::Formal => "formal",
        };
        let name = ident(&self.name)?;
        if !names.insert(name.to_string()) {
            return Err(format!("Duplicate test marker {name}"));
        }
        writeln!(
            out,
            "  {kind} {name} of {module} :{}",
            location(files, &self.loc)?
        )
        .unwrap();
        for (key, value) in &self.params {
            writeln!(out, "    {} = {}", ident(key)?, value.render()?).unwrap();
        }
        Ok(())
    }
}
