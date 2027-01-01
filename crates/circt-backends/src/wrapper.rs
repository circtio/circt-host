//! A wrapper only depends on the imported module signatures. Lower it
//! independently, then append its implementation to the original module
//! using the worker's typed symbol table and verifier.
use crate::design::{Design, Port, Res};
use circt_builder::{emit_wrapper, Direction, ExternalPort, ExternalType, Module};
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    module: Module,
}

#[derive(Serialize)]
struct Linked<'a> {
    construction: &'static str,
    linked: &'a str,
    generated: &'a str,
    files: Vec<String>,
}

fn external_port(module: &str, port: &Port) -> Res<ExternalPort> {
    let ty = if port.ty == "!seq.clock" {
        ExternalType::Clock
    } else if port.width != 0 && port.ty == format!("i{}", port.width) {
        ExternalType::UInt(port.width)
    } else {
        return Err(format!(
            "Unsupported wrapper port {module}.{} of type {}",
            port.name, port.ty
        ));
    };
    let direction = match port.direction {
        "in" => Direction::In,
        "out" => Direction::Out,
        other => return Err(format!("Invalid wrapper port direction {other}")),
    };
    Ok(ExternalPort {
        name: port.name.clone(),
        direction,
        ty,
    })
}

impl Design {
    pub fn wrap(&self, data: &[u8]) -> Res<Vec<u8>> {
        let Request { module } = serde_json::from_slice(data)
            .map_err(|e| format!("Invalid wrapper construction: {e}"))?;
        let names: IndexSet<&str> = module
            .instances
            .iter()
            .map(|inst| inst.module_name.as_str())
            .collect();
        if !names.contains(self.top()) {
            return Err(format!(
                "Wrapper must instantiate imported top {}",
                self.top()
            ));
        }
        if self.definitions().contains_key(&module.name) {
            return Err(format!("Wrapper name already defined: {}", module.name));
        }

        let mut dependencies = Vec::with_capacity(names.len());
        for name in names {
            let child = self
                .definitions()
                .get(name)
                .ok_or_else(|| format!("Unknown wrapper dependency {name}"))?;
            let ports = child
                .ports
                .iter()
                .map(|port| external_port(name, port))
                .collect::<Res<Vec<_>>>()?;
            dependencies.push((name.to_string(), ports));
        }

        // An imported implementation is already elaborated. Binding a
        // different parameter value without regenerating it would silently
        // connect a wrapper to the wrong specialization.
        for inst in &module.instances {
            let name = &inst.module_name;
            let params = self.definitions()[name]
                .attributes
                .get("parameters")
                .and_then(serde_json::Value::as_object);
            for (key, value) in &inst.parameters {
                let fixed = params
                    .and_then(|p| p.get(key))
                    .ok_or_else(|| format!("Unknown wrapper parameter {name}.{key}"))?;
                if !matches!(fixed, serde_json::Value::Number(n) if n.as_str() == value) {
                    return Err(format!(
                        "Imported parameter {name}.{key} is fixed at {fixed}"
                    ));
                }
            }
        }

        let source = emit_wrapper(module, dependencies)?;
        let wrapper = self.tools().lower(source.firrtl.as_bytes(), false)?;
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
            construction: circt_builder::typed::FORMAT,
            linked: std::str::from_utf8(&linked).map_err(|_| "Invalid linked MLIR")?,
            generated: std::str::from_utf8(&wrapper).map_err(|_| "Invalid wrapper MLIR")?,
            files: source.files,
        })
        .map_err(|e| e.to_string())
    }
}
