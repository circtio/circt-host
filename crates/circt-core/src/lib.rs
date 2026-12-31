//! Shared hardware compiler. LLVM, CIRCT, and vendor compilers remain in
//! isolated processes. Clients may use the safe Rust API or the C facade.
pub use circt_backends::*;
mod compiler;
mod typed_export;
pub use circt_builder as builder;
#[cfg(feature = "import")]
pub use circt_import as import;
#[cfg(feature = "import")]
pub use circt_raise as raise;
pub use compiler::{query, Input};

use serde_json::{json, Value};
use std::path::PathBuf;

/// Long-lived owner of compiler configuration, never an LLVM context.
#[derive(Clone, Debug)]
pub struct Context {
    pub tools: Toolchain,
}

impl Context {
    pub fn new(worker_dir: impl Into<PathBuf>) -> Self {
        Self {
            tools: Toolchain::new(worker_dir),
        }
    }

    /// Dispatch a single language boundary request. Large MLIR and model
    /// buffers travel as bytes. Construction batches live only for this call.
    pub fn request(&self, op: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        match op {
            "lower-firrtl" | "lower-latches" => {
                return self.tools.lower(data, op == "lower-latches")
            }
            "definitions" => {
                let records = self.tools.host("inspect", &[] as &[&str], data)?;
                return serde_json::to_vec(&read_definitions(&records)?).map_err(|e| e.to_string());
            }
            "library-modules" => {
                return serde_json::to_vec(&Design::library_modules(&self.tools, data)?)
                    .map_err(|e| e.to_string())
            }
            "lowering-digest" => return lowering_digest(&self.tools).map(String::into_bytes),
            name if name.starts_with("host.") => {
                let command = &name[5..];
                let Some((size, payload)) = data.split_first_chunk::<4>() else {
                    return Err("Missing host options".into());
                };
                let (options, source) = payload
                    .split_at_checked(u32::from_le_bytes(*size) as usize)
                    .ok_or("Truncated host options")?;
                let args: Vec<String> =
                    serde_json::from_slice(options).map_err(|e| e.to_string())?;
                return self
                    .tools
                    .host(command, &args, source)
                    .map_err(|e| format!("CIRCT {command} failed\n{e}"));
            }
            "optimize" => return optimize(&self.tools, data),
            "check-tools" => {
                if !matches!(data, b"mlir" | b"firrtl" | b"builder") {
                    return Err("Expected mlir, firrtl or builder".into());
                }
                Toolchain::tool("circt-opt")?;
                if data != b"mlir" {
                    Toolchain::tool("firtool")?;
                }
                return Ok(Vec::new());
            }
            "verify" => return self.tools.verify(data),
            "verified" => {
                let bytes = self.tools.verify(data)?;
                let mut reply = fingerprint(data, &bytes).into_bytes();
                reply.extend_from_slice(&bytes);
                return Ok(reply);
            }
            "version" => return Ok(RELEASE.as_bytes().to_vec()),
            _ => {}
        }
        let value: Value =
            serde_json::from_slice(data).map_err(|e| format!("Invalid {op} request: {e}"))?;
        let response = match op {
            "build" => builder::build(value)?,
            "typed.export" => typed_export::export(&self.tools, value)?,
            "specialize" => builder::specialize(value)?,
            #[cfg(feature = "import")]
            name if name.starts_with("import.") => import::request(&self.tools, name, value)?,
            #[cfg(feature = "import")]
            name if name.starts_with("raise.") => raise::request(name, value)?,
            name if name.starts_with("rtl.") => rtl::request(&self.tools, name, value)?,
            "capabilities" => {
                json!({"protocol":1,"release":RELEASE,"verification":true,"builder":true,"typed":builder::typed::FORMAT,"typed_export":true,"import":cfg!(feature="import")})
            }
            _ => return Err(format!("Unsupported compiler operation {op}")),
        };
        serde_json::to_vec(&response).map_err(|e| e.to_string())
    }
}
