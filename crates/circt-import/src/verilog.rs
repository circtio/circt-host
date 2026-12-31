//! Run Moore and Slang with the same compilation options. Neither reader
//! consumes the other's output, and only Rust compares and interprets them.
use super::*;
use circt_raise::verilog::{self, Design, Input};
use std::{fs, path::PathBuf};

const EXTRACTOR: &str = include_str!("../python/slang.py");

#[derive(Default, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerilogRequest {
    pub path: PathBuf,
    pub top: String,
    #[serde(default)]
    pub include_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub defines: Map<String, Value>,
    #[serde(default)]
    pub parameters: Map<String, Value>,
    #[serde(default)]
    pub bindings: Map<String, Value>,
    pub source_root: Option<PathBuf>,
}

fn integral(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn options(req: &VerilogRequest) -> Result<Vec<String>> {
    if verilog::identifier(&req.top).is_err() {
        return Err("Source import requires a Verilog top module".into());
    }
    let mut options = vec![];
    for dir in &req.include_dirs {
        options.push(format!(
            "-I{}",
            std::path::absolute(dir)
                .map_err(|e| e.to_string())?
                .display()
        ));
    }
    for (flag, values) in [("-D", &req.defines), ("-G", &req.parameters)] {
        for (name, value) in values {
            if verilog::identifier(name).is_err() {
                return Err(format!("Invalid Verilog identifier {name:?}"));
            }
            let value = match value {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if flag == "-G" && !integral(&value) {
                return Err(format!("Expected an integer override for {name}"));
            }
            options.push(format!("{flag}{name}={value}"));
        }
    }
    for (key, value) in &req.bindings {
        let valid = key.split_once('.').is_some_and(|(name, pin)| {
            verilog::identifier(name).is_ok() && verilog::identifier(pin).is_ok()
        });
        if !valid || !value.is_number() || !integral(&value.to_string()) {
            return Err(format!(
                "Expected a Module.port binding to an integer, got {key:?} => {value}"
            ));
        }
    }
    Ok(options)
}

/// Run the embedded extraction adapter in an isolated process. The adapter
/// returns canonical source facts, with no target names or lowering choices.
fn slang(path: &std::path::Path, top: &str, options: &[String]) -> Result<Design> {
    let python = std::env::var_os("CIRCT_SLANG_PYTHON").unwrap_or_else(|| "python3".into());
    let req = json!({"path":path,"top":top,"options":options});
    let facts=Toolchain::run(Command::new(python).env("PYTHONSAFEPATH","1").args(["-B","-c",EXTRACTOR]),req.to_string().as_bytes())
        .map_err(|e|format!("Slang source import failed. Set CIRCT_SLANG_PYTHON to Python with pyslang==10.0.0\n{e}"))?;
    serde_json::from_slice(&facts).map_err(|e| format!("Invalid Slang source facts: {e}"))
}

pub fn read_verilog(tools: &Toolchain, req: &VerilogRequest) -> Result<Value> {
    let (input, source, moore) = extract_verilog(tools, req)?;
    verilog::raise(&input, source, &moore)
}

/// Produce independent, verified pre-lowering facts for replay and inspection.
pub fn extract_verilog(
    tools: &Toolchain,
    req: &VerilogRequest,
) -> Result<(Input, Design, Modules)> {
    let options = options(req)?;
    let path = std::path::absolute(&req.path).map_err(|e| e.to_string())?;
    let root = fs::canonicalize(
        req.source_root
            .as_deref()
            .or_else(|| path.parent())
            .ok_or("Missing source root")?,
    )
    .map_err(|e| format!("Invalid source root: {e}"))?;
    let tool = Toolchain::tool("circt-verilog")?;
    let mlir = Toolchain::run(
        Command::new(tool)
            .args(["--ir-moore", "--mlir-print-debuginfo"])
            .arg(format!("--top={}", req.top))
            .args(&options)
            .arg(&path),
        &[],
    )
    .map_err(|e| format!("Moore import failed\n{e}"))?;
    let moore = inspect_source_modules(tools, &mlir)?;
    drop(mlir);
    let source = slang(&path, &req.top, &options)?;
    let input = Input {
        top: req.top.clone(),
        root,
        parameters: req.parameters.clone(),
        bindings: req.bindings.clone(),
    };
    Ok((input, source, moore))
}
