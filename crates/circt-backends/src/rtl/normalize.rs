//! LLHD normalization is shared by direct imports, command-line conversion,
//! ARC preparation and native model compilation.
use super::{stubs, Result, Toolchain};
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) const SYNTAX: &[&str] = &[
    "--llhd-sig2reg",
    "--canonicalize",
    "--llhd-lower-processes",
    "--llhd-wrap-procedural-ops",
    "--llhd-inline-calls",
    "--llhd-hoist-signals",
    "--llhd-remove-control-flow",
    "--llhd-mem2reg",
    "--llhd-deseq",
    "--llhd-sig2reg",
    "--canonicalize",
];
const PROMOTE: &[&str] = &[
    "--llhd-combine-drives",
    "--llhd-sig2reg",
    "--canonicalize",
    "--llhd-deseq",
    "--llhd-sig2reg",
    "--canonicalize",
];
const SWEEP: &[&str] = &[
    "--llhd-lower-processes",
    "--llhd-unroll-loops",
    "--llhd-remove-control-flow",
    "--canonicalize",
    "--cse",
    "--llhd-sig2reg",
    "--canonicalize",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    path: PathBuf,
    #[serde(default)]
    wired_or: Vec<String>,
    #[serde(default)]
    stub_modules: Vec<stubs::Stub>,
}

pub(super) fn request(tools: &Toolchain, input: Value) -> Result<Value> {
    let req: Request =
        serde_json::from_value(input).map_err(|e| format!("Invalid normalization request: {e}"))?;
    let input = read(tools, &req.path)?;
    let normalized = normalize_input(tools, &req.path, input, &req.wired_or, &req.stub_modules)?;
    serde_json::to_value(normalized).map_err(|e| e.to_string())
}

pub(super) fn read(tools: &Toolchain, path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bytes = if bytes.starts_with(crate::tools::BYTECODE) {
        tools.host("project", &[] as &[&str], &bytes)?
    } else {
        bytes
    };
    String::from_utf8(bytes).map_err(|_| format!("Invalid UTF-8 MLIR in {}", path.display()))
}

pub(super) fn lower(
    path: &Path,
    passes: &[impl AsRef<std::ffi::OsStr>],
    debug: bool,
) -> Result<String> {
    let mut opt = Command::new(Toolchain::tool("circt-opt")?);
    opt.args(passes);
    if debug {
        opt.arg("--mlir-print-debuginfo");
    }
    let output = Toolchain::run(opt.arg(path), &[])
        .map_err(|e| format!("CIRCT core normalization failed.\n{e}"))?;
    String::from_utf8(output).map_err(|_| "Invalid UTF-8 in normalized CIRCT module".into())
}

/// Return normalized assembly and an ordered record of the applied passes.
/// The input is left untouched, even if validation or specialization fails.
pub fn normalize(
    tools: &Toolchain,
    path: &Path,
    wired_or: &[String],
) -> Result<(String, Vec<String>)> {
    let original = read(tools, path)?;
    normalize_text(tools, path, original, wired_or)
}

pub(super) fn normalize_input(
    tools: &Toolchain,
    path: &Path,
    input: String,
    wired_or: &[String],
    stub_modules: &[stubs::Stub],
) -> Result<(String, Vec<String>)> {
    if stub_modules.is_empty() {
        return normalize_text(tools, path, input, wired_or);
    }

    // Remove unsupported bodies before asking LLHD to lower them. Downstream
    // passes read a file, so stage this exact checked input away from the source.
    let stubbed = stubs::apply(tools, &input, stub_modules)?;
    let tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    super::write(tmp.path(), &stubbed)?;
    let (text, mut passes) = normalize_text(tools, tmp.path(), stubbed, wired_or)?;
    passes.insert(0, "stub-modules".into());
    Ok((text, passes))
}

fn normalize_text(
    tools: &Toolchain,
    path: &Path,
    input: String,
    wired_or: &[String],
) -> Result<(String, Vec<String>)> {
    if !input.contains("llhd.") || summary(tools, &input)?.llhd.is_none() {
        return Ok((input, vec![]));
    }
    let mut passes: Vec<_> = SYNTAX.iter().chain(PROMOTE).copied().collect();
    let mut text = lower(path, &passes, true)?;
    if text.contains("llhd.process") || text.contains("llhd.combinational") {
        // Specialize event controls before generic CFG folding introduces
        // arith.select. One sweep of a wait can expose another process.
        let mut flow = SWEEP.repeat(2);
        flow.extend(["--map-arith-to-comb", "--canonicalize"]);
        let code = tools.verify(text.as_bytes())?;
        let specialized = tools.host("lower-processes", &[] as &[&str], &code)?;
        let stage = tempfile::tempdir().map_err(|e| e.to_string())?;
        let file = stage.path().join("specialized.mlir");
        super::write(&file, specialized)?;
        text = lower(&file, &flow, true)?;
        passes.push("lower-processes");
        passes.extend(flow);
    }
    if text.contains("llhd.") {
        let code = tools.verify(text.as_bytes())?;
        let resolved = tools.host("resolve-signals", wired_or, &code)?;
        text = String::from_utf8(resolved).map_err(|_| "Invalid UTF-8 after resolving signals")?;
        passes.push("resolve-signals");
    }
    Ok((text, passes.into_iter().map(String::from).collect()))
}

#[derive(Default)]
pub(super) struct Summary {
    pub modules: Vec<String>,
    pub externals: Vec<String>,
    pub llhd: Option<String>,
}

pub(super) fn summary(tools: &Toolchain, text: &str) -> Result<Summary> {
    let raw = tools.host("hw-summary", &[] as &[&str], text.as_bytes())?;
    let mut info = Summary::default();
    for item in raw.split(|&b| b == 0).filter(|field| !field.is_empty()) {
        let name = std::str::from_utf8(&item[1..])
            .map_err(|_| "Invalid HW symbol")?
            .to_owned();
        match item[0] {
            b'D' => info.modules.push(name),
            b'X' => info.externals.push(name),
            b'L' => info.llhd = Some(name),
            _ => return Err("Malformed HW summary".into()),
        }
    }
    Ok(info)
}
