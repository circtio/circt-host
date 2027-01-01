//! The frontend boundary accepts typed construction, exact FIRRTL replay, or
//! HW dialect assembly/bytecode. A compiled design owns all inspection data.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::Map;
use std::collections::HashMap;

pub enum Input<'a> {
    Mlir(&'a [u8]),
    Firrtl(&'a str),
    Builder(builder::Circuit),
    Typed(builder::typed::Circuit),
}
impl Context {
    pub fn compile(
        &self,
        input: Input<'_>,
        top: Option<&str>,
        allow_latches: bool,
    ) -> Result<Design, String> {
        match input {
            Input::Mlir(data) => {
                if allow_latches {
                    return Err("The latch pipeline requires FIRRTL input".into());
                }
                Design::from_mlir(&self.tools, data, top)
            }
            Input::Firrtl(data) => Design::from_firrtl(&self.tools, data, top, allow_latches),
            Input::Typed(circuit) => {
                if allow_latches {
                    return Err("Typed designs require explicit state".into());
                }
                let generated = circuit.emit()?;
                Design::from_firrtl(&self.tools, &generated.firrtl, top, false)
            }
            Input::Builder(circuit) => {
                let generated = circuit.emit()?;
                Design::from_firrtl(
                    &self.tools,
                    &generated.firrtl,
                    top,
                    allow_latches || !generated.latches.is_empty(),
                )
            }
        }
    }
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>, String> {
    serde_json::to_vec(value).map_err(|e| e.to_string())
}
fn options<T: for<'a> Deserialize<'a>>(data: &[u8]) -> Result<T, String> {
    serde_json::from_slice(if data.is_empty() { b"{}" } else { data })
        .map_err(|e| format!("Invalid design options: {e}"))
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Projection {
    prefix: String,
    files: Map<String, Value>,
    hints: Option<Value>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    backend: String,
    target: String,
    #[serde(default = "default_abi")]
    abi: u32,
    #[serde(default)]
    options: Map<String, Value>,
    model_id: Option<String>,
}
fn default_abi() -> u32 {
    PLAN_VERSION
}

/// Byte-valued C requests. Rust callers normally use the typed methods on Design.
pub fn query(design: &Design, op: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    match op {
        "bytecode" => Ok(design.bytecode().to_vec()),
        "mlir" => Ok(design.mlir().to_vec()),
        "firrtl" => design
            .firrtl()
            .map(|s| s.as_bytes().to_vec())
            .ok_or_else(|| "This design has no original FIRRTL source".into()),
        "wrap" => design.wrap(data),
        name if name.starts_with("rtl.") => rtl::query(design, name, data),
        "project" => design.projected(),
        "build-model" => {
            let model = design.build_model(&options::<Build>(data)?)?;
            Ok(model
                .directory()
                .to_str()
                .ok_or("Model directory must be UTF-8")?
                .as_bytes()
                .to_vec())
        }
        "metadata" => json_bytes(
            &json!({"top":design.top(),"fingerprint":design.fingerprint(),"profile":PROFILE,
                "complete":design.hierarchy().len()==design.definitions().len(),"hierarchy":design.hierarchy(),"ports":design.interface(),
                "external":design.hierarchy().iter().filter(|name|design.definitions()[*name].is_external()).collect::<Vec<_>>()
            }),
        ),
        // Keep board topology checks proportional to the selected top. A
        // full definitions request can include millions of operations.
        "top-instances" => {
            let mut children = Map::new();
            for (_, op) in design.definitions()[design.top()].instances() {
                let name = op.attribute("instanceName")?;
                let target = op.attribute("moduleName")?;
                if children
                    .insert(name.to_owned(), Value::from(target))
                    .is_some()
                {
                    return Err(op.error(&format!("duplicate top instance {name}")));
                }
            }
            json_bytes(&children)
        }
        "definitions" => json_bytes(design.definitions()),
        "feedback-independent" => json_bytes(&design.independent_feedback()?),
        "physical-names" => json_bytes(&design.physical_names()?),
        "synth" => json_bytes(&design.synth()?),
        "flat" => json_bytes(&design.flat(&options::<Projection>(data)?.prefix)?),
        "modules" => {
            let p: Projection = options(data)?;
            let hints = match p.hints {
                Some(map) => verified_names(&design.source_map(&p.files)?, &map),
                None => HashMap::new(),
            };
            json_bytes(&design.modules_with_names(&hints)?)
        }
        "source-map" => json_bytes(&design.source_map(&options::<Projection>(data)?.files)?),
        "model-key" | "plan" => {
            let spec: Identity = options(data)?;
            let key = design.model_key(&spec.backend, &spec.target, spec.abi, &spec.options)?;
            if op == "model-key" {
                return Ok(key.into_bytes());
            }
            if spec.abi != PLAN_VERSION {
                return Err(format!("Unsupported plan ABI {}", spec.abi));
            }
            design.plan(spec.model_id.as_deref().unwrap_or(&key))
        }
        _ => Err(format!("Unsupported design operation {op}")),
    }
}
