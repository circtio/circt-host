//! Source import at the pre-lowering CIRCT boundary.
//! Never embed LLVM, Slang, Python or a language frontend in the caller.
mod compile;
mod decode;
pub use compile::{
    compile_mixed, compile_verilog, verilog_args, verilog_mlir, CompileRequest, Emission,
    VerilogMlirRequest,
};
pub mod mixed;
mod verilog;
pub use verilog::{extract_verilog, read_verilog, VerilogRequest};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
pub use circt_backends::Toolchain;
use circt_raise::{
    source::{Modules, Operation},
    Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Serialize)]
pub struct ToolOutput {
    pub success: bool,
    pub command: String,
    pub stdout: String,
    pub stderr: String,
    pub output_path: PathBuf,
    pub tool: String,
}

fn escape(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    let mut out = String::new();
    for c in s.chars() {
        if c == '\n' {
            out.push_str("'\n'");
            continue;
        }
        if !c.is_ascii_alphanumeric() && !"_-,.:/@".contains(c) {
            out.push('\\')
        }
        out.push(c);
    }
    out
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirrtlRequest {
    pub text: String,
    pub top: Option<String>,
    pub path: Option<String>,
    #[serde(default)]
    pub parameters: Map<String, Value>,
}

pub fn inspect_source(tools: &Toolchain, bytes: &[u8]) -> Result<Operation> {
    let raw = tools
        .host("inspect-source", &[] as &[&str], bytes)
        .map_err(|e| format!("CIRCT inspect-source failed\n{e}"))?;
    decode::source(&raw)
}

pub fn inspect_source_modules(tools: &Toolchain, bytes: &[u8]) -> Result<Modules> {
    let raw = tools
        .host("inspect-source-modules", &[] as &[&str], bytes)
        .map_err(|e| format!("CIRCT inspect-source-modules failed\n{e}"))?;
    decode::modules(&raw)
}

/// Recover a fixed, elaborated circuit. Keep the when regions, registers,
/// types, aggregate directions and locations intact through width inference.
pub fn read_firrtl(tools: &Toolchain, input: &FirrtlRequest) -> Result<Value> {
    if !input.parameters.is_empty() {
        return Err("Elaborated FIRRTL has a fixed configuration".into());
    }
    const PASSES: &str = concat!(
        "--pass-pipeline=builtin.module(firrtl.circuit(",
        "firrtl.module(firrtl-lower-chirrtl),firrtl-infer-widths,firrtl-infer-resets))"
    );
    let parsed = Toolchain::run(
        Command::new(Toolchain::tool("firtool")?).args([
            "--format=fir",
            "--parse-only",
            "--mlir-print-debuginfo",
            "-",
        ]),
        input.text.as_bytes(),
    )
    .map_err(|e| format!("firtool FIRRTL import failed\n{e}"))?;
    let typed = tools
        .opt(&parsed, &[PASSES, "--mlir-print-debuginfo", "-"])
        .map_err(|e| format!("circt-opt FIRRTL import failed\n{e}"))?;
    let root = inspect_source(tools, &typed)?;
    let mut report =
        circt_raise::firrtl::raise(&root, input.top.as_deref(), input.path.as_deref())?;
    report["metadata"]["input_sha256"] = json!(format!("{:x}", Sha256::digest(&input.text)));
    report["metadata"]["compiler"] = json!(circt_backends::RELEASE);
    Ok(report)
}

/// Access both the verified definitions and their language-independent
/// source plans. Each plan indexes the corresponding module arena.
pub fn read_hw(tools: &Toolchain, input: &[u8], top: Option<&str>) -> Result<Value> {
    let design = circt_backends::Design::from_mlir(tools, input, top)?;
    let modules = design.local_modules()?;
    let plans = modules
        .iter()
        .map(circt_raise::hw::raise)
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"top":design.top(),"modules":modules,"plans":plans}))
}

pub fn request(tools: &Toolchain, op: &str, payload: Value) -> Result<Value> {
    match op {
        "import.hw" => {
            let bytes = BASE64
                .decode(payload["mlir"].as_str().ok_or("Missing encoded MLIR")?)
                .map_err(|e| e.to_string())?;
            read_hw(tools, &bytes, payload["top"].as_str())
        }
        "import.verilog_args" => Ok(
            json!({"args":verilog_args(serde_json::from_value(payload["extra_args"].clone()).map_err(|e|e.to_string())?)?}),
        ),
        "import.verilog_mlir" => Ok(json!(verilog_mlir(
            tools,
            &serde_json::from_value(payload).map_err(|e| e.to_string())?
        )?)),
        "import.compile_verilog" | "import.compile_mixed" => {
            let req = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            let emission = if op == "import.compile_verilog" {
                compile_verilog(tools, &req)?
            } else {
                compile_mixed(tools, &req)?
            };
            Ok(json!(emission))
        }
        name if name.starts_with("import.mixed") || name.starts_with("import.ghdl_") => {
            mixed::request(name, payload)
        }
        "import.verilog_facts" => {
            let (input, source, moore) = extract_verilog(
                tools,
                &serde_json::from_value(payload).map_err(|e| e.to_string())?,
            )?;
            Ok(
                json!({"top":input.top,"root":input.root,"parameters":input.parameters,"bindings":input.bindings,
                      "source":source,"moore":moore}),
            )
        }
        "import.verilog" => read_verilog(
            tools,
            &serde_json::from_value(payload).map_err(|e| e.to_string())?,
        ),
        "import.firrtl" => read_firrtl(
            tools,
            &serde_json::from_value(payload).map_err(|e| e.to_string())?,
        ),
        "import.inspect_source" | "import.inspect_source_modules" => {
            let data = BASE64
                .decode(payload["mlir"].as_str().ok_or("Missing encoded MLIR")?)
                .map_err(|e| e.to_string())?;
            if op == "import.inspect_source" {
                serde_json::to_value(inspect_source(tools, &data)?)
            } else {
                serde_json::to_value(inspect_source_modules(tools, &data)?)
            }
            .map_err(|e| e.to_string())
        }
        _ => Err(format!("Unsupported import operation {op}")),
    }
}
