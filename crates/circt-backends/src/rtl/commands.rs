//! Shared firtool and Arcilator argument construction. Command strings are
//! diagnostics only. Processes always receive the original argument vector.
use super::{Design, Result, Toolchain};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

const LOWERING: &str = "--lowering-options=disallowMuxInlining,disallowPortDeclSharing,disallowLocalVariables,locationInfoStyle=none,omitVersionComment";
const SPLIT_FUNCTIONS: &str = "--split-funcs-threshold=100";

#[derive(Serialize)]
pub(super) struct Stage {
    pub success: bool,
    pub command: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub output_path: String,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passes: Option<Vec<String>>,
}

impl Stage {
    pub fn completed(tool: &str, path: &str) -> Self {
        Self {
            success: true,
            command: None,
            stdout: String::new(),
            stderr: String::new(),
            output_path: path.to_owned(),
            tool: tool.to_owned(),
            skipped: None,
            passes: None,
        }
    }
    pub fn skipped(tool: &str, path: &str) -> Self {
        Self {
            skipped: Some(true),
            ..Self::completed(tool, path)
        }
    }
    pub fn failed(tool: &str, path: &str, diagnostic: String) -> Self {
        Self {
            success: false,
            stderr: diagnostic,
            ..Self::completed(tool, path)
        }
    }
    pub fn run(args: &[String], path: &str) -> Self {
        Self::run_with_input(args, path, &[])
    }
    fn run_with_input(args: &[String], path: &str, input: &[u8]) -> Self {
        let tool = &args[0];
        let mut result = Self::completed(tool, path);
        result.command = Some(shell_join(args));
        let command = Toolchain::tool(tool)
            .and_then(|exe| Toolchain::capture(Command::new(exe).args(&args[1..]), input));
        match command {
            Ok(output) => {
                result.success = output.status.success();
                result.stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                result.stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            }
            Err(message) => {
                result.success = false;
                result.stderr = if Toolchain::find(tool).is_err() {
                    format!("Tool not found: {message}")
                } else {
                    message
                };
            }
        }
        result
    }
}

pub(super) fn shell_join(args: &[String]) -> String {
    let mut text = String::new();
    for (i, arg) in args.iter().enumerate() {
        if i != 0 {
            text.push(' ');
        }
        if arg.is_empty() {
            text.push_str("''");
        }
        for ch in arg.chars() {
            if ch == '\n' {
                text.push_str("'\n'");
                continue;
            }
            if !(ch.is_ascii_alphanumeric() || "_-.,:+/@".contains(ch)) {
                text.push('\\');
            }
            text.push(ch);
        }
    }
    text
}

fn firtool() -> String {
    "firtool".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    mlir_path: String,
    out_path: String,
    #[serde(default = "firtool")]
    tool: String,
    #[serde(default)]
    extra_args: Vec<String>,
    input_format: Option<String>,
    #[serde(default)]
    split: bool,
}

impl Export {
    fn command(&self) -> Vec<String> {
        let mut args = vec![
            self.tool.clone(),
            self.mlir_path.clone(),
            if self.split {
                "--split-verilog"
            } else {
                "--verilog"
            }
            .into(),
            "-o".into(),
            self.out_path.clone(),
        ];
        if !self
            .extra_args
            .iter()
            .any(|a| a.starts_with("--lowering-options="))
        {
            args.push(LOWERING.into());
        }
        if !self.extra_args.iter().any(|a| a.starts_with("--format=")) {
            args.push(format!(
                "--format={}",
                self.input_format.as_deref().unwrap_or("mlir")
            ));
        }
        args.extend(self.extra_args.iter().cloned());
        args
    }
    fn run(&self, tools: &Toolchain) -> Stage {
        if Path::new(&self.tool)
            .file_name()
            .and_then(|name| name.to_str())
            != Some("firtool")
        {
            let mut failed = Stage::failed(
                &self.tool,
                &self.out_path,
                "Verilog export requires firtool from the pinned CIRCT release".into(),
            );
            failed.command = Some(shell_join(std::slice::from_ref(&self.tool)));
            return failed;
        }
        let mut args = self.command();
        if args.iter().any(|a| a == "--format=mlir") && Path::new(&self.mlir_path).is_file() {
            let prepared = std::fs::read(&self.mlir_path)
                .map_err(|e| format!("{}: {e}", self.mlir_path))
                .and_then(|bytes| tools.verilog_presets(&bytes));
            match prepared {
                Err(e) => return Stage::failed(&self.tool, &self.out_path, e),
                Ok(Some(input)) => {
                    args[1] = "-".into();
                    return Stage::run_with_input(&args, &self.out_path, &input);
                }
                Ok(None) => {}
            }
        }
        Stage::run(&args, &self.out_path)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arcilator {
    mlir_path: String,
    state_file: String,
    out_path: String,
    #[serde(default)]
    extra_args: Vec<String>,
}

pub(super) fn arcilator(input: &str, layout: &str, output: &str, extra: &[String]) -> Vec<String> {
    // The native and WASM adapters own model storage and clocking. A
    // standalone driver introduces calls to the JIT-only runtime.
    let mut args = vec!["arcilator".into(), input.into()];
    if !extra.iter().any(|a| a.starts_with("--no-generate-driver")) {
        args.push("--no-generate-driver".into());
    }
    if !extra
        .iter()
        .any(|a| a.starts_with("--split-funcs-threshold="))
    {
        args.push(SPLIT_FUNCTIONS.into());
    }
    args.extend(extra.iter().cloned());
    args.extend([format!("--state-file={layout}"), "-o".into(), output.into()]);
    args
}

pub(super) fn request(tools: &Toolchain, op: &str, data: Value) -> Result<Value> {
    match op {
        "rtl.export" | "rtl.export-command" => {
            let params: Export =
                serde_json::from_value(data).map_err(|e| format!("Invalid firtool export: {e}"))?;
            if op == "rtl.export" {
                serde_json::to_value(params.run(tools))
            } else {
                serde_json::to_value(params.command())
            }
        }
        "rtl.arcilator-command" => {
            let params: Arcilator = serde_json::from_value(data)
                .map_err(|e| format!("Invalid Arcilator command: {e}"))?;
            serde_json::to_value(arcilator(
                &params.mlir_path,
                &params.state_file,
                &params.out_path,
                &params.extra_args,
            ))
        }
        _ => return Err(format!("Unsupported RTL operation {op}")),
    }
    .map_err(|e| e.to_string())
}

impl Toolchain {
    /// Only the export copy gets scalar storage. The original model keeps
    /// its packed arrays for inspection, memory recognition and replay.
    pub fn verilog_presets(&self, input: &[u8]) -> Result<Option<Vec<u8>>> {
        if std::str::from_utf8(input)
            .is_ok_and(|s| !s.contains("preset") || !s.contains("seq.firreg"))
        {
            return Ok(None);
        }
        let packed = self.host("verilog-presets", &[] as &[&str], input)?;
        Ok((!packed.is_empty()).then_some(packed))
    }
}

pub(super) fn verilog(tools: &Toolchain, input: &[u8], extra_args: &[String]) -> Result<Vec<u8>> {
    let args = Export {
        tool: firtool(),
        mlir_path: "-".into(),
        out_path: "-".into(),
        split: false,
        input_format: None,
        extra_args: extra_args.to_vec(),
    }
    .command();
    let packed = tools.verilog_presets(input)?;
    Toolchain::run(
        Command::new(Toolchain::tool("firtool")?).args(&args[1..]),
        packed.as_deref().unwrap_or(input),
    )
}

impl Design {
    /// Emit Verilog for the selected top and all reachable definitions.
    pub fn verilog(&self, extra_args: &[String]) -> Result<Vec<u8>> {
        verilog(self.tools(), &self.projected()?, extra_args)
    }

    /// Return the private, flattened HW/Seq input used by the native Arcilator
    /// adapter. This path intentionally avoids the standalone convert-to-arcs pass.
    pub fn arcilator_input(&self) -> Result<Vec<u8>> {
        let projected = self
            .tools()
            .host("project", self.hierarchy(), self.bytecode())?;
        super::arc::input(self, projected)
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Options {
    #[serde(default)]
    extra_args: Vec<String>,
}

pub fn query(design: &Design, op: &str, data: &[u8]) -> Result<Vec<u8>> {
    let options: Options = if data.is_empty() {
        Options::default()
    } else {
        serde_json::from_slice(data).map_err(|e| format!("Invalid RTL options: {e}"))?
    };
    match op {
        "rtl.verilog" => design.verilog(&options.extra_args),
        "rtl.arcilator-input" if options.extra_args.is_empty() => design.arcilator_input(),
        _ => Err(format!("Unsupported RTL query or arguments: {op}")),
    }
}
