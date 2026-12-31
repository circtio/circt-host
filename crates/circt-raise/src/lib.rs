//! Recover editable, language-neutral hardware from typed input facts.
//! This library starts after parsing. It never calls a host-language runtime,
//! invokes CIRCT, or replays the input text as the generated design.
pub mod firrtl;
pub mod hw;
pub mod source;
pub mod verilog;

use serde_json::Value;
use source::{Operation, Summaries};

pub type Result<T> = std::result::Result<T, String>;

/// JSON boundary for clients with an already verified operation tree.
pub fn request(op: &str, mut payload: Value) -> Result<Value> {
    match op {
        "raise.hw" => {
            let module = serde_json::from_value(payload["module"].take())
                .map_err(|e| format!("Invalid hardware module: {e}"))?;
            let hints = if let Some(value) = payload.get_mut("hints") {
                serde_json::from_value(value.take())
                    .map_err(|e| format!("Invalid hardware hints: {e}"))?
            } else {
                hw::Hints::default()
            };
            serde_json::to_value(hw::with_hints(&module, &hints)?).map_err(|e| e.to_string())
        }
        "raise.verilog" => {
            let design = serde_json::from_value(payload["source"].take())
                .map_err(|e| format!("Invalid Slang facts: {e}"))?;
            let moore = serde_json::from_value(payload["moore"].take())
                .map_err(|e| format!("Invalid Moore summary: {e}"))?;
            let input = serde_json::from_value(payload)
                .map_err(|e| format!("Invalid Verilog parameters: {e}"))?;
            verilog::raise(&input, design, &moore)
        }
        "raise.source_modules" | "raise.firrtl" => {
            let root: Operation = serde_json::from_value(payload["root"].take())
                .map_err(|e| format!("Invalid {op} source tree (expected FIRRTL or Moore): {e}"))?;
            if op == "raise.source_modules" {
                return serde_json::to_value(Summaries::from_tree(&root)?)
                    .map_err(|e| e.to_string());
            }
            firrtl::raise(&root, payload["top"].as_str(), payload["path"].as_str())
        }
        _ => Err(format!("Unsupported raising operation {op}")),
    }
}
