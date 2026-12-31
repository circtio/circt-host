//! RTL to executable HW MLIR. The source raising readers deliberately stop
//! before this pipeline: Moore still describes the source processes there.
use super::{escape, mixed, Result, ToolOutput, Toolchain};
use circt_backends::{rtl, Design};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileRequest {
    pub path: PathBuf,
    pub top: Option<String>,
    pub out_dir: Option<PathBuf>,
    #[serde(default)]
    pub tool_args: Vec<String>,
    #[serde(default)]
    pub wired_or: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Emission {
    pub mlir: String,
    pub top: Option<String>,
    pub files: Vec<PathBuf>,
    pub provenance: Map<String, Value>,
}

impl Emission {
    pub fn design(&self, tools: &Toolchain) -> Result<Design> {
        Design::from_mlir(tools, self.mlir.as_bytes(), self.top.as_deref())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerilogMlirRequest {
    pub verilog_path: PathBuf,
    pub out_path: PathBuf,
    pub tool: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

/// Reject earlier output modes here. A caller requesting Moore should use
/// extract_verilog, and must not receive that result as executable MLIR.
pub fn verilog_args(mut args: Vec<String>) -> Result<Vec<String>> {
    let mut modes = args.iter().filter(|a| a.starts_with("--ir-"));
    match (modes.next().map(String::as_str), modes.next()) {
        (None, _) => args.insert(0, "--ir-hw".into()),
        (Some("--ir-hw"), None) => {}
        _ => return Err("Verilog import requires a single --ir-hw core IR output".into()),
    }
    if !args.iter().any(|s| s == "--detect-memories") {
        args.insert(0, "--detect-memories".into());
    }
    Ok(args)
}

#[derive(Default)]
struct Pipeline {
    commands: Vec<String>,
    messages: String,
}

impl Pipeline {
    fn record(&mut self, tool: &str, args: &[&str]) {
        self.commands.push(
            std::iter::once(tool)
                .chain(args.iter().copied())
                .map(escape)
                .collect::<Vec<_>>()
                .join(" "),
        );
    }

    fn run(&mut self, tool: &str, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        self.record(tool, args);
        let output = Toolchain::capture(Command::new(Toolchain::tool(tool)?).args(args), input)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(if stderr.is_empty() {
                format!("{tool} failed ({})", output.status)
            } else {
                stderr.into_owned()
            });
        }
        self.messages.push_str(&stderr);
        Ok(output.stdout)
    }

    fn host(&mut self, tools: &Toolchain, op: &str, args: &[&str], data: &[u8]) -> Result<Vec<u8>> {
        let result = tools.host(op, args, data);
        if op != "materialize-initializers" || !matches!(&result, Ok(data) if data.is_empty()) {
            let exe = if op == "attach-presets" {
                "circt-host"
            } else {
                "circt-host-import"
            };
            self.record(
                &tools.bin().join(exe).to_string_lossy(),
                &[&[op][..], args].concat(),
            );
        }
        result
    }

    fn lower(
        &mut self,
        tools: &Toolchain,
        tool: &str,
        args: &[String],
        source: &str,
    ) -> Result<String> {
        let mut parse: Vec<_> = args
            .iter()
            .map(|arg| {
                if arg == "--ir-hw" {
                    "--ir-moore"
                } else {
                    arg.as_str()
                }
            })
            .collect();
        // The worker checks the original output declaration if Moore erased
        // a port initializer. Keep these internal locations even when the
        // caller wants the final HW assembly without debug information.
        parse.retain(|arg| !arg.starts_with("--mlir-print-debuginfo"));
        parse.extend(["--mlir-print-debuginfo", source]);
        let mut data = self.run(tool, &parse, &[])?;
        // Catch the signal/register relationship between register inference
        // and canonicalization. Skip the extra passes for ordinary hardware.
        let llhd = self.host(tools, "materialize-initializers", &[source], &data)?;
        if !llhd.is_empty() {
            let wrapped = self.run(
                "circt-opt",
                &["--llhd-wrap-procedural-ops", "--emit-bytecode"],
                &llhd,
            )?;
            let flow = self.host(tools, "lower-scf", &[], &wrapped)?;
            let mut passes = vec!["--llhd-inline-calls", "--symbol-dce"];
            if parse.contains(&"--sroa") {
                passes.push("--sroa");
            }
            passes.extend([
                "--llhd-mem2reg",
                "--llhd-hoist-signals",
                "--llhd-deseq",
                "--emit-bytecode",
            ]);
            let inferred = self.run("circt-opt", &passes, &flow)?;
            data = self.host(tools, "attach-presets", &[], &inferred)?;
        }
        let mut flags = vec!["--format=mlir", "--ir-hw"];
        // Keep declared Verilog bit ports at module boundaries. In 1.162,
        // automatic promotion across wide instances can even try to cast a
        // data bus to a clock. The registers still use explicit seq.to_clock
        // operations. Pass a caller's opt-in on the final lowering, too.
        if !args
            .iter()
            .any(|a| a.split('=').next() == Some("--infer-clock-ports"))
        {
            flags.push("--infer-clock-ports=false");
        }
        for arg in args {
            let flag = arg.split('=').next().unwrap_or_default();
            if (matches!(flag, "--detect-memories" | "--sroa" | "--infer-clock-ports")
                || flag.starts_with("--mlir-"))
                && (arg != "--sroa" || llhd.is_empty())
            {
                flags.push(arg);
            }
        }
        flags.push("-");
        String::from_utf8(self.run(tool, &flags, &data)?)
            .map_err(|e| format!("Expected HW MLIR text: {e}"))
    }
}

/// Preserve the command transcript (including successful-stage warnings)
/// even on parse errors. Never write a partial frontend result.
pub fn verilog_mlir(tools: &Toolchain, request: &VerilogMlirRequest) -> Result<ToolOutput> {
    let tool = request.tool.as_deref().unwrap_or("circt-verilog");
    let mut pipeline = Pipeline::default();
    let path = request.verilog_path.to_string_lossy();
    let result = if Path::new(tool)
        .file_name()
        .is_some_and(|name| name == "circt-verilog")
    {
        let args = verilog_args(request.extra_args.clone())?;
        pipeline.lower(tools, tool, &args, &path)
    } else {
        let mut args: Vec<_> = request.extra_args.iter().map(String::as_str).collect();
        args.push(&path);
        pipeline.record(tool, &args);
        Err(format!("Tool '{tool}' is not supported for Verilog import in this flow. Verilog import requires circt-verilog."))
    };
    let success = result.is_ok();
    let stdout = match result {
        Ok(text) => {
            let output = &request.out_path;
            if let Some(dir) = output.parent() {
                fs::create_dir_all(dir)
                    .map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
            }
            fs::write(output, &text)
                .map_err(|e| format!("Cannot write {}: {e}", output.display()))?;
            text
        }
        Err(error) => {
            pipeline.messages.push_str(&error);
            String::new()
        }
    };
    Ok(ToolOutput {
        success,
        stdout,
        stderr: pipeline.messages,
        command: pipeline.commands.join(" | "),
        output_path: request.out_path.clone(),
        tool: tool.into(),
    })
}

// Slang uses paths relative to its working directory in source locations.
// Match its labels without canonicalizing symlinks.
fn source_label(path: &Path) -> Result<PathBuf> {
    let source = mixed::absolute(path)?;
    let dir = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut result = PathBuf::new();
    for base in dir.ancestors() {
        if let Ok(suffix) = source.strip_prefix(base) {
            return Ok(result.join(suffix));
        }
        result.push("..");
    }
    Ok(source)
}

pub fn compile_verilog(tools: &Toolchain, request: &CompileRequest) -> Result<Emission> {
    compile(tools, request, false)
}

pub fn compile_mixed(tools: &Toolchain, request: &CompileRequest) -> Result<Emission> {
    compile(tools, request, true)
}

fn compile(tools: &Toolchain, request: &CompileRequest, mixed: bool) -> Result<Emission> {
    let temp;
    let out_dir = match &request.out_dir {
        Some(dir) => dir.as_path(),
        None => {
            temp = tempfile::tempdir().map_err(|e| e.to_string())?;
            temp.path()
        }
    };
    fs::create_dir_all(out_dir).map_err(|e| format!("Cannot create {}: {e}", out_dir.display()))?;
    let mut top = request.top.clone();
    let mut args = vec!["--mlir-print-debuginfo".into()];
    args.extend(request.tool_args.iter().cloned());
    let mut provenance = Map::new();
    let (source, files) = if mixed {
        let path = &request.path;
        let manifest = path
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|ext| {
                matches!(ext.to_ascii_lowercase().as_str(), "yaml" | "yml" | "json")
            });
        let mut stage = mixed::stage(&mixed::Request {
            input: (!manifest).then(|| path.clone()),
            manifest: manifest.then(|| path.clone()),
            top: top.clone(),
            out_dir: out_dir.into(),
        })?;
        if top.is_none() {
            top = stage["top_name"].as_str().map(str::to_owned);
        }
        let entry = stage["pure_verilog_entry_path"]
            .as_str()
            .ok_or("Missing mixed entry point")?
            .into();
        args.extend(
            serde_json::from_value::<Vec<String>>(stage["tool_args"].take())
                .map_err(|e| e.to_string())?,
        );
        provenance =
            serde_json::from_value(stage["provenance"].take()).map_err(|e| e.to_string())?;
        let files = provenance["source_files"]
            .as_array()
            .ok_or("Missing mixed sources")?
            .iter()
            .map(|f| source_label(Path::new(f["path"].as_str().ok_or("Missing source path")?)))
            .collect::<Result<Vec<_>>>()?;
        (entry, files)
    } else {
        (request.path.clone(), vec![source_label(&request.path)?])
    };
    if let Some(name) = &top {
        if !args.iter().any(|a| a.starts_with("--top=")) {
            args.insert(0, format!("--top={name}"))
        }
    }
    let result = verilog_mlir(
        tools,
        &VerilogMlirRequest {
            verilog_path: source,
            out_path: out_dir.join("frontend.mlir"),
            tool: None,
            extra_args: args,
        },
    )?;
    if !result.success {
        return Err(format!("circt-verilog failed\n{}", result.stderr));
    }
    drop(result.stdout);
    let (mlir, passes) = rtl::normalize(tools, &result.output_path, &request.wired_or)?;
    provenance.insert("command".into(), json!(result.command));
    provenance.insert("passes".into(), json!(passes));
    provenance.insert("wired_or".into(), json!(request.wired_or));
    Ok(Emission {
        mlir,
        top,
        files,
        provenance,
    })
}
