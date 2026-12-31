//! Optional CIRCT services. Keep identifiers and typed metadata separate
//! from user-supplied SystemVerilog file contents.
use super::*;
use serde_json::json;
use std::fmt::Write;

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Parameter {
    Integer(i64),
    Unsigned(u64),
    Real(f64),
    Text(String),
}

impl Parameter {
    pub(super) fn render(&self) -> Result<String> {
        Ok(match self {
            Self::Integer(n) => n.to_string(),
            Self::Unsigned(n) => n.to_string(),
            Self::Real(n) if n.is_finite() => format!("{n:?}"),
            Self::Real(_) => return Err("Non-finite parameter".into()),
            Self::Text(s) => quoted(s)?,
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
    DontTouch { signal: String },
    Inline,
    Flatten,
    NoDedup,
    Attribute { signal: String, value: String },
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
pub struct Metadata {
    pub name: String,
    #[serde(rename = "class")]
    pub class_name: String,
    pub fields: IndexMap<String, Property>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Property {
    Integer {
        value: String,
    },
    Double {
        value: f64,
    },
    Bool {
        value: bool,
    },
    String {
        value: String,
    },
    Path {
        value: String,
    },
    List {
        items: Vec<Property>,
    },
    Reference {
        name: String,
        #[serde(rename = "class")]
        class_name: String,
    },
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

impl Property {
    fn ty(&self) -> Result<String> {
        Ok(match self {
            Self::Integer { .. } => "Integer".into(),
            Self::Double { .. } => "Double".into(),
            Self::Bool { .. } => "Bool".into(),
            Self::String { .. } => "String".into(),
            Self::Path { .. } => "Path".into(),
            Self::Reference { class_name, .. } => format!("Inst<{}>", ident(class_name)?),
            Self::List { items } => {
                let ty = items.first().ok_or("Empty untyped property list")?.ty()?;
                for item in items {
                    if item.ty()? != ty {
                        return Err("Inconsistent property list types".into());
                    }
                }
                format!("List<{ty}>")
            }
        })
    }
    fn value(&self) -> Result<String> {
        Ok(match self {
            Self::Integer { value } => format!("Integer({})", crate::emit::integer(value)?),
            Self::Double { value } if value.is_finite() => format!("Double({value:?})"),
            Self::Double { .. } => return Err("Non-finite object property".into()),
            Self::String { value } => format!("String({})", quoted(value)?),
            Self::Path { value } => format!("path({})", quoted(value)?),
            Self::Bool { value } => format!("Bool({value})"),
            Self::List { items } => format!(
                "{}({})",
                self.ty()?,
                items
                    .iter()
                    .map(Self::value)
                    .collect::<Result<Vec<_>>>()?
                    .join(", ")
            ),
            Self::Reference { name, .. } => format!("_circt_object_{}", ident(name)?),
        })
    }
}

impl Metadata {
    fn declaration(&self) -> Result<String> {
        let mut def = format!("  class {}:\n", ident(&self.class_name)?);
        let mut outputs = String::new();
        let mut body = String::new();
        if self.fields.is_empty() {
            return Err("A metadata class needs fields".into());
        }
        for (key, field) in &self.fields {
            ident(key)?;
            let ty = field.ty()?;
            writeln!(def, "    input _arg_{key}: {ty}").unwrap();
            writeln!(outputs, "    output {key}: {ty}").unwrap();
            writeln!(body, "    propassign {key}, _arg_{key}").unwrap();
        }
        Ok(def + &outputs + &body)
    }
    pub(super) fn emit(&self, ports: &mut String, body: &mut String) -> Result<()> {
        let name = ident(&self.name)?;
        let object = format!("_circt_object_{name}");
        writeln!(ports, "    output {name}: Inst<{}>", self.class_name).unwrap();
        writeln!(body, "    object {object} of {}", self.class_name).unwrap();
        for (key, field) in &self.fields {
            writeln!(
                body,
                "    propassign {object}._arg_{key}, {}",
                field.value()?
            )
            .unwrap();
        }
        writeln!(body, "    propassign {name}, {object}").unwrap();
        Ok(())
    }
}

impl Module {
    fn emit_annotations(&self, top: &str, annotations: &mut Vec<serde_json::Value>) -> Result<()> {
        let target = format!("~{top}|{}", self.name);
        if let Some(external) = &self.external {
            ident(&external.defname)?;
            if let Some(text) = &external.inline {
                if text.trim().is_empty() || text.contains('\0') {
                    return Err("Empty or invalid inline RTL".into());
                }
                annotations.push(
                    json!({"class":"firrtl.transforms.BlackBoxInlineAnno","target":target,
                    "name":format!("{}.sv",self.name),"text":text}),
                );
            }
        }
        let writers: HashSet<_> = self
            .items
            .iter()
            .filter_map(|item| match item.operation {
                Operation::Write { memory, .. } => Some(memory),
                _ => None,
            })
            .collect();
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
                    initial: Some(words),
                    ..
                } if writers.contains(&id) => {
                    for (index, raw) in words.iter().enumerate() {
                        let cell = presets::Cell {
                            name: image_cell(name, index),
                            ty: r#type,
                            selector: String::new(),
                            data: raw,
                        };
                        cell.annotate(&target, annotations)?;
                    }
                }
                _ => (),
            }
        }
        for annotation in &self.annotations {
            use Annotation::*;
            let entry = match annotation {
                DontTouch { signal } => {
                    json!({"class":"firrtl.transforms.DontTouchAnnotation","target":format!("{target}>{}",ident(signal)?)})
                }
                Inline => json!({"class":"firrtl.passes.InlineAnnotation","target":target}),
                Flatten => json!({"class":"firrtl.transforms.FlattenAnnotation","target":target}),
                NoDedup => json!({"class":"firrtl.transforms.NoDedupAnnotation","target":target}),
                Attribute { signal, value } => {
                    json!({"class":"firrtl.AttributeAnnotation","target":format!("{target}>{}",ident(signal)?),"description":value})
                }
            };
            annotations.push(entry);
        }
        Ok(())
    }
}

fn check_layers(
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
    pub(super) fn preamble(&self, names: &HashSet<String>) -> Result<String> {
        let mut annotations = vec![];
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
            m.emit_annotations(&self.top, &mut annotations)?;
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
        let mut out = format!("FIRRTL version {FIRRTL_VERSION}\ncircuit {}:", self.top);
        if !annotations.is_empty() {
            write!(
                out,
                " %[{}]",
                serde_json::to_string(&annotations).map_err(|e| e.to_string())?
            )
            .unwrap();
        }
        out.push('\n');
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
