//! Give each elaborated definition a stable name before constructing its
//! operations. Child indices never enter the signature, so visiting unrelated
//! generators in a different order does not affect specialized symbols.
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hierarchy {
    pub top: usize,
    pub modules: Vec<Specialization>,
}

/// Definitions are in child-first order. Each child maps the instance
/// identifier to an earlier definition, which may have other users.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Specialization {
    pub name: String,
    pub generator: Option<String>,
    #[serde(default)]
    pub parameters: BTreeMap<String, Value>,
    #[serde(default)]
    pub memory_data: IndexMap<String, Value>,
    #[serde(default)]
    pub children: IndexMap<String, usize>,
}

impl Specialization {
    fn symbol(&self, children: &IndexMap<&str, &str>) -> Result<String, String> {
        // Keep the original signature encoding for replay. Parameter keys
        // sort lexically. Memories and child instances follow declaration order.
        let generator = &self.generator;
        let params = self.parameters.iter().collect::<Vec<_>>();
        let images = &self.memory_data;
        let mut digest = Sha256::new();
        match (images.is_empty(), children.is_empty()) {
            (true, true) => serde_json::to_writer(&mut digest, &(generator, params)),
            (true, false) => serde_json::to_writer(&mut digest, &(generator, params, children)),
            (false, true) => serde_json::to_writer(&mut digest, &(generator, params, images)),
            (false, false) => {
                serde_json::to_writer(&mut digest, &(generator, params, images, children))
            }
        }
        .map_err(|e| e.to_string())?;
        let hex = format!("{:x}", digest.finalize());
        Ok(format!("{}__{}", self.name, &hex[..12]))
    }
}

impl Hierarchy {
    pub fn names(&self) -> Result<Vec<String>, String> {
        if self.top >= self.modules.len() {
            return Err(format!("Invalid specialization top {}", self.top));
        }
        let mut counts = HashMap::new();
        for module in &self.modules {
            *counts.entry(&module.name).or_insert(0usize) += 1;
        }
        let mut names: Vec<String> = Vec::with_capacity(self.modules.len());
        let mut seen = HashSet::new();
        for (index, module) in self.modules.iter().enumerate() {
            let mut children = IndexMap::new();
            for (instance, &child) in &module.children {
                let symbol = names.get(child).ok_or_else(|| {
                    format!(
                        "Invalid child binding {}.{instance} at definition {index}: {child}",
                        module.name
                    )
                })?;
                children.insert(instance.as_str(), symbol.as_str());
            }
            let name = if index == self.top || counts[&module.name] == 1 {
                module.name.clone()
            } else {
                module.symbol(&children)?
            };
            if !seen.insert(name.clone()) {
                return Err(format!("Conflicting CIRCT module names: {name}"));
            }
            names.push(name);
        }
        Ok(names)
    }
}

pub fn specialize(payload: Value) -> Result<Value, String> {
    let hierarchy: Hierarchy = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid specialization request: {e}"))?;
    Ok(json!({ "names": hierarchy.names()? }))
}
