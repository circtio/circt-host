//! Typed hardware construction for native and foreign frontends.
//! The result is canonical FIRRTL source, including all annotations needed
//! to replay the same build with the original tools and latch policy.
mod common;
mod expr;
mod infix;
mod memory;
mod model;
mod normalize;
mod packed;
mod specialize;
mod state;
pub mod typed;
mod wrapper;

use indexmap::IndexMap;
pub use infix::infix_width;
pub use model::*;
use normalize::{Adapter, Interface};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use specialize::{specialize, Hierarchy, Specialization};
pub use wrapper::{emit_wrapper, ExternalPort, ExternalType};

pub use typed::FIRRTL_VERSION;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Circuit {
    pub top: String,
    pub modules: Vec<Module>,
}

#[derive(Debug, Serialize)]
pub struct Emission {
    pub firrtl: String,
    pub latches: Vec<String>,
    pub files: Vec<String>,
}

impl Circuit {
    pub fn new(top: impl Into<String>, modules: Vec<Module>) -> Self {
        Self {
            top: top.into(),
            modules,
        }
    }

    pub fn emit(self) -> Result<Emission, String> {
        let top = self.top.clone();
        let fragment = self.render(Vec::new(), Vec::new())?;
        let firrtl = assemble(&top, &fragment.interfaces, &fragment.annotations)? + &fragment.body;
        Ok(Emission {
            firrtl,
            files: fragment.files,
            latches: fragment.latches,
        })
    }

    /// Convert the original construction graph to ordinary v2 operations.
    /// Keep latch labels alongside the graph for the compiler's checked
    /// latch mode. Typed construction itself never opts into that mode.
    pub fn into_typed(self) -> Result<(typed::Circuit, Vec<String>), String> {
        let definitions = self.definitions(Vec::new())?;
        if !definitions.contains_key(&self.top) {
            return Err(format!("Unknown FIRRTL top {}", self.top));
        }
        let mut circuit = typed::Circuit {
            format: typed::FORMAT.to_owned(),
            top: self.top.clone(),
            modules: Vec::with_capacity(self.modules.len()),
            layers: vec![],
        };
        let latches = self.normalize(&definitions, |module| {
            circuit.modules.push(module);
            Ok(())
        })?;
        Ok((circuit, latches))
    }

    // Definitions may be supplied in any order. Resolve leaves first
    // without recursing on the caller's stack or reordering emitted modules.
    fn check_hierarchy(
        &self,
        defs: &IndexMap<String, Interface>,
        external: usize,
    ) -> Result<(), String> {
        let mut parents = vec![Vec::new(); self.modules.len()];
        let mut remaining = vec![0usize; self.modules.len()];
        let mut ready = Vec::new();
        for (i, module) in self.modules.iter().enumerate() {
            let mut names = std::collections::HashSet::new();
            for inst in &module.instances {
                if !names.insert(&inst.name) {
                    return Err(format!("Duplicate instance {}.{}", module.name, inst.name));
                }
                let child = defs.get_index_of(&inst.module_name).ok_or_else(|| {
                    format!("Missing definition {} in {}", inst.module_name, module.name)
                })?;
                if let Some(local) = child.checked_sub(external) {
                    remaining[i] += 1;
                    parents[local].push(i);
                }
            }
            if remaining[i] == 0 {
                ready.push(i);
            }
        }
        while let Some(leaf) = ready.pop() {
            for &i in &parents[leaf] {
                remaining[i] -= 1;
                if remaining[i] == 0 {
                    ready.push(i);
                }
            }
        }
        if let Some(index) = remaining.iter().position(|n| *n != 0) {
            return Err(format!(
                "Recursive CIRCT hierarchy below {}",
                self.modules[index].name
            ));
        }
        Ok(())
    }

    fn definitions(
        &self,
        dependencies: Vec<Interface>,
    ) -> Result<IndexMap<String, Interface>, String> {
        normalize::check_names(self.modules.iter().map(|m| m.name.as_str()), "module")?;
        let mut definitions = IndexMap::new();
        for iface in dependencies {
            iface.validate()?;
            if definitions.insert(iface.name.clone(), iface).is_some() {
                return Err("Duplicate dependency".into());
            }
        }
        let dep_count = definitions.len();
        for module in &self.modules {
            if definitions.contains_key(&module.name) {
                return Err(format!("Duplicate definition {}", module.name));
            }
            definitions.insert(module.name.clone(), Interface::new(module)?);
        }
        self.check_hierarchy(&definitions, dep_count)?;
        Ok(definitions)
    }

    fn normalize(
        self,
        definitions: &IndexMap<String, Interface>,
        mut accept: impl FnMut(typed::Module) -> Result<(), String>,
    ) -> Result<Vec<String>, String> {
        let mut latches = vec![];
        for module in self.modules {
            accept(Adapter::new(module, definitions).normalize(&mut latches)?)?;
        }
        Ok(latches)
    }

    fn render(
        self,
        dependencies: Vec<Interface>,
        stubs: Vec<typed::Module>,
    ) -> Result<Fragment, String> {
        let dep_count = dependencies.len();
        let definitions = self.definitions(dependencies)?;
        let top = self.top.clone();
        let mut compilation = typed::Compilation::new(&top, definitions.keys().cloned().collect())?;
        for mut stub in stubs {
            compilation.module(&mut stub)?;
        }
        let latches = self.normalize(&definitions, |mut module| compilation.module(&mut module))?;
        Ok(Fragment {
            body: compilation.body,
            interfaces: definitions.into_values().skip(dep_count).collect(),
            annotations: compilation.annotations,
            latches,
            files: compilation.files.into_iter().collect(),
        })
    }
}

fn assemble(
    top: &str,
    modules: &[Interface],
    annotations: &[impl Serialize],
) -> Result<String, String> {
    let names = modules.iter().map(|m| m.name.as_str()).collect::<Vec<_>>();
    normalize::check_names(names.iter().copied(), "module")?;
    if !names.contains(&top) {
        return Err(format!("Unknown FIRRTL top {top}"));
    }
    typed::header(top, annotations)
}

#[derive(Serialize)]
struct Fragment {
    body: String,
    interfaces: Vec<Interface>,
    annotations: Vec<Value>,
    files: Vec<String>,
    latches: Vec<String>,
}

/// Large designs use bounded, child-first groups. Clients need only hold the
/// interface summaries of earlier children, not their expression arenas.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    top: String,
    #[serde(default)]
    modules: Vec<Module>,
    #[serde(default)]
    dependencies: Vec<Interface>,
    #[serde(default)]
    fragment: bool,
    #[serde(default)]
    header: Option<Header>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    names: Vec<String>,
    annotations: Vec<Annotation>,
}

// Only these annotation shapes cross the v1 fragment/header boundary.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotation {
    class: String,
    target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

/// Accept one language-neutral construction batch at the public C boundary.
/// Most designs fit in a single request and return a complete circuit.
pub fn build(payload: Value) -> Result<Value, String> {
    let mut result = build_request(payload)?;
    result["construction"] = Value::from(typed::FORMAT);
    Ok(result)
}

fn build_request(payload: Value) -> Result<Value, String> {
    if payload.get("format").is_some() {
        let circuit: typed::Circuit = serde_json::from_value(payload)
            .map_err(|e| format!("Invalid typed construction: {e}"))?;
        return serde_json::to_value(circuit.emit()?).map_err(|e| e.to_string());
    }
    let request: Batch = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid hardware construction: {e}"))?;
    if let Some(header) = request.header {
        if request.fragment || !request.modules.is_empty() || !request.dependencies.is_empty() {
            return Err("Unexpected modules in header request".into());
        }
        let defs = header
            .names
            .into_iter()
            .map(|name| Interface {
                name,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        return Ok(
            serde_json::json!({"header":assemble(&request.top, &defs, &header.annotations)?}),
        );
    }
    let circuit = Circuit::new(request.top, request.modules);
    let output = if request.fragment {
        serde_json::to_value(circuit.render(request.dependencies, Vec::new())?)
    } else {
        if !request.dependencies.is_empty() {
            return Err("Unexpected dependencies for a complete circuit".into());
        }
        serde_json::to_value(circuit.emit()?)
    };
    output.map_err(|e| e.to_string())
}
