//! Send child-first groups without keeping the arena of an entire SoC in
//! memory. Decisions about widths and declarations happen in Compilation,
//! whether a client submits one module, many modules, or a complete circuit.
use super::*;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    format: String,
    top: String,
    modules: Option<Vec<Module>>,
    layers: Option<Vec<Layer>>,
    fragment: Option<bool>,
    dependencies: Option<Vec<Interface>>,
    header: Option<Header>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Interface {
    name: String,
    r#type: Type,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    names: Vec<String>,
    annotations: Vec<EmittedAnnotation>,
}

#[derive(Serialize)]
struct Response {
    construction: &'static str,
    #[serde(flatten)]
    output: Output,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Output {
    Circuit(Emission),
    Header {
        header: String,
    },
    Fragment {
        body: String,
        interfaces: Vec<Interface>,
        annotations: Vec<EmittedAnnotation>,
        files: IndexSet<String>,
        latches: Vec<String>,
    },
}

impl Header {
    fn assemble(self, top: &str) -> Result<Output> {
        let mut names = HashSet::with_capacity(self.names.len());
        for name in &self.names {
            if !names.insert(ident(name)?) {
                return Err(format!("Duplicate module {name}"));
            }
        }
        if !names.contains(top) {
            return Err(format!("Unknown top {top}"));
        }
        let prefix = format!("~{top}|");
        for annotation in &self.annotations {
            let target = annotation
                .target()
                .strip_prefix(&prefix)
                .ok_or("Annotation targets another circuit")?;
            let name = match target.split_once('>') {
                Some((name, pin)) => {
                    ident(pin)?;
                    name
                }
                None => target,
            };
            if !names.contains(name) {
                return Err(format!("Unknown annotation target {name}"));
            }
        }
        Ok(Output::Header {
            header: header(top, &self.annotations)?,
        })
    }
}

impl Request {
    fn emit(self) -> Result<Response> {
        check_format(&self.format)?;
        let output = if let Some(header) = self.header {
            if self.modules.is_some()
                || self.layers.is_some()
                || self.dependencies.is_some()
                || self.fragment.is_some()
            {
                return Err("A header request accepts only format, top and header".into());
            }
            header.assemble(&self.top)?
        } else {
            let modules = self
                .modules
                .filter(|m| !m.is_empty())
                .ok_or("Expected a non-empty module list")?;
            if self.fragment.unwrap_or(false) {
                if self.layers.is_some_and(|layers| !layers.is_empty()) {
                    return Err("Layers require a complete circuit".into());
                }
                fragment(&self.top, modules, self.dependencies.unwrap_or_default())?
            } else {
                if self.dependencies.is_some() {
                    return Err("A complete circuit cannot depend on external batches".into());
                }
                let circuit = Circuit {
                    format: self.format,
                    top: self.top,
                    modules,
                    layers: self.layers.unwrap_or_default(),
                };
                Output::Circuit(circuit.emit()?)
            }
        };
        Ok(Response {
            construction: FORMAT,
            output,
        })
    }
}

fn fragment(top: &str, modules: Vec<Module>, dependencies: Vec<Interface>) -> Result<Output> {
    let mut c = Compilation::new(top)?;
    let count = dependencies.len();
    for Interface { name, r#type } in dependencies {
        ident(&name)?;
        if !c.names.insert(name.clone()) {
            return Err(format!("Duplicate dependency {name}"));
        }
        let Type::Bundle { fields } = &r#type else {
            return Err(format!("Expected a typed port bundle for {name}"));
        };
        for port in fields {
            ident(&port.name)?;
        }
        r#type.render()?;
        c.interfaces.insert(name, r#type);
    }
    for mut module in modules {
        if !module.domains.is_empty()
            || !module.objects.is_empty()
            || !module.tests.is_empty()
            || module
                .items
                .iter()
                .any(|item| matches!(item.operation, Operation::Choice { .. }))
        {
            return Err(format!(
                "{} uses circuit-wide declarations. Submit the complete circuit",
                module.name
            ));
        }
        extensions::check_layers(&module.body, &IndexMap::new(), "")?;
        c.module(&mut module)?;
    }
    Ok(Output::Fragment {
        body: c.body,
        interfaces: c
            .interfaces
            .into_iter()
            .skip(count)
            .map(|(name, r#type)| Interface { name, r#type })
            .collect(),
        annotations: c.annotations,
        files: c.files,
        latches: c.latches,
    })
}

/// Build a versioned typed request supplied by an in-process JSON client.
pub fn build(payload: Value) -> Result<Value> {
    let req: Request =
        serde_json::from_value(payload).map_err(|e| format!("Invalid typed construction: {e}"))?;
    serde_json::to_value(req.emit()?).map_err(|e| e.to_string())
}

/// Decode the C ABI byte buffer directly into typed items. Large batches
/// avoid a second full JSON object tree and a second copy of the FIRRTL.
pub fn build_bytes(payload: &[u8]) -> Result<Vec<u8>> {
    let req: Request =
        serde_json::from_slice(payload).map_err(|e| format!("Invalid typed construction: {e}"))?;
    serde_json::to_vec(&req.emit()?).map_err(|e| e.to_string())
}
