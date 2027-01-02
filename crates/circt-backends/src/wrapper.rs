//! Link one typed module against a verified design. Existing implementations
//! remain untouched. Only their port declarations enter the FIRRTL graph.
use crate::design::{Design, Port, Res};
use circt_builder::{Circuit, External, Module, Operation, Type, FORMAT};
use indexmap::IndexSet;
use serde::Serialize;

#[derive(Serialize)]
struct Linked<'a> {
    construction: &'static str,
    linked: &'a str,
    generated: &'a str,
    files: Vec<String>,
}

fn external_port(module: &str, port: &Port) -> Res<Operation> {
    let r#type = if port.ty == "!seq.clock" {
        Type::Clock
    } else if port.width != 0 && port.ty == format!("i{}", port.width) {
        Type::Uint {
            width: Some(port.width),
        }
    } else {
        return Err(format!(
            "Unsupported wrapper port {module}.{} of type {}",
            port.name, port.ty
        ));
    };
    let name = port.name.clone();
    Ok(match port.direction {
        "in" => Operation::Input { name, r#type },
        "out" => Operation::Output { name, r#type },
        other => return Err(format!("Invalid wrapper port direction {other}")),
    })
}

impl Design {
    pub fn wrap(&self, data: &[u8]) -> Res<Vec<u8>> {
        let mut graph: Circuit = serde_json::from_slice(data)
            .map_err(|e| format!("Invalid wrapper construction: {e}"))?;
        let [module] = graph.modules.as_mut_slice() else {
            return Err("A wrapper must be one typed module".into());
        };
        if module.name != graph.top || graph.format != FORMAT {
            return Err(format!(
                "Expected one {FORMAT} wrapper module named {}",
                graph.top
            ));
        }
        if self.definitions().contains_key(&module.name) {
            return Err(format!("Wrapper name already defined: {}", module.name));
        }

        let mut names = IndexSet::new();
        for item in &mut module.items {
            let Operation::Instance {
                module: name,
                parameters,
                ..
            } = &mut item.operation
            else {
                continue;
            };
            let child = self
                .definitions()
                .get(name.as_str())
                .ok_or_else(|| format!("Unknown wrapper dependency {name}"))?;
            names.insert(name.clone());
            // These are assertions on a selected implementation, never
            // overrides. Regenerating that implementation is separate.
            let fixed = child
                .attributes
                .get("parameters")
                .and_then(serde_json::Value::as_object);
            for (key, value) in std::mem::take(parameters) {
                let param = fixed
                    .and_then(|map| map.get(&key))
                    .ok_or_else(|| format!("Unknown wrapper parameter {name}.{key}"))?;
                if !matches!(param,serde_json::Value::Number(n) if n.as_str() == value) {
                    return Err(format!(
                        "Imported parameter {name}.{key} is fixed at {param}"
                    ));
                }
            }
        }
        if !names.contains(self.top()) {
            return Err(format!(
                "Wrapper must instantiate imported top {}",
                self.top()
            ));
        }
        let mut declarations = Vec::with_capacity(names.len());
        for name in names {
            let mut stub = Module::new(&name);
            for port in &self.definitions()[&name].ports {
                stub.item(external_port(&name, port)?);
            }
            stub.external = Some(External {
                defname: name,
                inline: None,
                parameters: Default::default(),
            });
            declarations.push(stub);
        }
        graph.modules.splice(..0, declarations);
        let source = graph.emit()?;
        let wrapper = if source.latches.is_empty() {
            self.tools().lower(source.firrtl.as_bytes(), false)?
        } else {
            Self::from_firrtl(self.tools(), &source.firrtl, None, true)?
                .mlir()
                .to_vec()
        };
        let original = self.bytecode();
        let mut input = Vec::with_capacity(original.len() + wrapper.len());
        input.extend_from_slice(original);
        input.extend_from_slice(&wrapper);
        let code = self.tools().host(
            "link-wrapper",
            &[original.len().to_string(), "--emit-bytecode".to_string()],
            &input,
        )?;
        let linked = self.tools().print_with_locations(&code)?;
        serde_json::to_vec(&Linked {
            construction: FORMAT,
            linked: std::str::from_utf8(&linked).map_err(|_| "Invalid linked MLIR")?,
            generated: std::str::from_utf8(&wrapper).map_err(|_| "Invalid wrapper MLIR")?,
            files: source.files,
        })
        .map_err(|e| e.to_string())
    }
}
