//! Commands shared by individual tool invocations and ARC file staging.
use super::{
    arc::FLATTEN,
    commands::{shell_join, Stage},
    normalize, write, Result, Toolchain,
};
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn strip(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !line.trim_start().starts_with("dbg."))
        .collect()
}

pub(super) fn ensure_output(path: &Path) -> Result<()> {
    // A previously generated artifact may exist. Never follow it to a
    // different location, or overwrite the target of a hard link.
    if let Ok(meta) = fs::symlink_metadata(path) {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if !meta.is_file() {
            return Err(format!("Invalid ARC output {}", path.display()));
        }
        #[cfg(unix)]
        if meta.nlink() > 1 {
            return Err(format!("Linked ARC output {}", path.display()));
        }
    }
    Ok(())
}

pub(super) fn preferred(data: &Value) -> Option<&str> {
    let paths = [
        "flattened_cleaned_hwseq_mlir_path",
        "flattened_hwseq_mlir_path",
        "hwseq_mlir_path",
        "arc_mlir_path",
    ]
    .map(|key| data.get(key).and_then(Value::as_str));
    paths
        .iter()
        .copied()
        .flatten()
        .find(|path| Path::new(path).is_file())
        .or(paths[0])
        .or(paths[3])
        .or(paths[1])
        .or(paths[2])
}

pub(super) fn presets(tools: &Toolchain, input: &str, output: &str) -> Result<String> {
    let source = fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    let packed = tools.host("arc-presets", &[] as &[&str], &source)?;
    if packed.is_empty() {
        return Ok(input.to_owned());
    }
    let destination = Path::new(output);
    ensure_output(destination)?;
    write(destination, packed)?;
    Ok(output.to_owned())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finalize {
    arc_mlir_path: PathBuf,
    output_path: Option<PathBuf>,
    #[serde(default)]
    check_paths: Vec<PathBuf>,
}

impl Finalize {
    fn destination(&self) -> Result<PathBuf> {
        if let Some(path) = &self.output_path {
            return Ok(path.clone());
        }
        let path = &self.arc_mlir_path;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("Invalid ARC input path")?;
        let Some(base) = name.strip_suffix(".arc.mlir") else {
            return Ok(path.clone());
        };
        let base = if let Some((step, rest)) = base.split_once('.') {
            match step.parse::<u64>().ok().and_then(|n| n.checked_add(1)) {
                Some(next) => format!("{next:02}.{rest}"),
                None => base.to_owned(),
            }
        } else {
            base.to_owned()
        };
        Ok(path.with_file_name(format!("{base}.final.arc.mlir")))
    }
    fn run(&self, tools: &Toolchain) -> Result<PathBuf> {
        for path in self.check_paths.iter().filter(|p| p.is_file()) {
            let text = normalize::read(tools, path)?;
            if text.contains("llhd.") && normalize::summary(tools, &text)?.llhd.is_some() {
                return Err(format!(
                    "ARC preparation left LLHD operations in {}",
                    path.display()
                ));
            }
        }
        let result = self.destination()?;
        ensure_output(&result)?;
        if let Some(parent) = result.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?
        }
        write(
            &result,
            strip(&normalize::read(tools, &self.arc_mlir_path)?),
        )?;
        Ok(result)
    }
}

pub(super) fn syntax_args(input: &str, output: Option<&str>) -> Vec<String> {
    let mut args = vec!["circt-opt".to_owned()];
    args.extend(normalize::SYNTAX.iter().map(|s| s.to_string()));
    args.push(input.to_owned());
    if let Some(output) = output {
        args.extend(["-o".into(), output.to_owned()])
    }
    args
}

pub(super) fn syntax(tools: &Toolchain, input: &str, output: &str, stubs: bool) -> Result<Stage> {
    let args = syntax_args(input, Some(output));
    if stubs {
        let mut failed = Stage::failed(
            "circt-opt",
            output,
            "ARC syntax-only cleanup does not support stub_modules".into(),
        );
        failed.command = Some(shell_join(&args));
        return Ok(failed);
    }
    let source = normalize::read(tools, Path::new(input))?;
    let path = Path::new(output);
    ensure_output(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?
    }
    if source.contains("llhd.") {
        Ok(Stage::run(&args, output))
    } else {
        write(path, source)?;
        Ok(Stage::completed("circt-opt", output))
    }
}

pub(super) fn command(
    kind: &str,
    input: &str,
    output: &str,
    work: &Path,
    base: &str,
) -> Result<Vec<String>> {
    let path = Path::new(output);
    let mut args = vec!["circt-opt".into(), input.into()];
    match kind {
        "flatten" | "canonicalize" => {
            let (stage, suffix, label) = if kind == "flatten" {
                ("flatten", "flattened.hwseq.mlir", "flattened hwseq")
            } else {
                (
                    "cleanup",
                    "flattened.cleaned.hwseq.mlir",
                    "flattened cleanup",
                )
            };
            if path.parent() != Some(work) {
                return Err(format!(
                    "{stage} output path must stay inside the ARC prep work dir"
                ));
            }
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Missing ARC output path")?;
            let tail = format!("{base}.{suffix}");
            if !(name == tail
                || name.ends_with(&format!(".{tail}"))
                || kind == "canonicalize" && input == output)
            {
                return Err(format!(
                    "{stage} output file must use the {label} naming convention"
                ));
            }
            if kind == "flatten" {
                args.push(format!("--pass-pipeline={FLATTEN}"))
            } else {
                args.extend(["--canonicalize".into(), "--cse".into()])
            }
        }
        "to_arc" => args.extend([
            "--convert-to-arcs".into(),
            "--arc-split-loops".into(),
            "--arc-canonicalizer".into(),
        ]),
        _ => return Err(format!("Unknown ARC command {kind}")),
    }
    args.extend(["-o".into(), output.into()]);
    Ok(args)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    kind: String,
    input_path: String,
    output_path: Option<String>,
    #[serde(default)]
    work_dir: PathBuf,
    #[serde(default)]
    base_name: String,
    #[serde(default)]
    has_stubs: bool,
}

impl Step {
    fn run(self, tools: &Toolchain, execute: bool) -> Result<Value> {
        if self.kind == "syntax" && !execute {
            return Ok(syntax_args(&self.input_path, self.output_path.as_deref()).into());
        }
        let output = self
            .output_path
            .as_deref()
            .ok_or("Missing ARC output path")?;
        if self.kind == "syntax" {
            return serde_json::to_value(syntax(tools, &self.input_path, output, self.has_stubs)?)
                .map_err(|e| e.to_string());
        }
        let args = command(
            &self.kind,
            &self.input_path,
            output,
            &self.work_dir,
            &self.base_name,
        )?;
        if !execute {
            return Ok(args.into());
        }
        ensure_output(Path::new(output))?;
        serde_json::to_value(Stage::run(&args, output)).map_err(|e| e.to_string())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlFlow {
    input_path: PathBuf,
    passes: Option<Vec<String>>,
}

pub(super) fn request(tools: &Toolchain, op: &str, data: Value) -> Result<Value> {
    match op {
        "rtl.arc-step" | "rtl.arc-command" => {
            let step: Step = serde_json::from_value(data).map_err(|e| e.to_string())?;
            step.run(tools, op == "rtl.arc-step")
        }
        "rtl.control-flow" => {
            let req: ControlFlow = serde_json::from_value(data).map_err(|e| e.to_string())?;
            let text = if let Some(passes) = req.passes {
                normalize::lower(&req.input_path, &passes, true)?
            } else {
                normalize::lower(&req.input_path, normalize::SYNTAX, false)?
            };
            Ok(Value::String(text))
        }
        "rtl.preferred-input" => Ok(preferred(&data).into()),
        "rtl.arc-presets" => {
            let input = data
                .get("input_path")
                .and_then(Value::as_str)
                .ok_or("Missing ARC input path")?;
            let output = data
                .get("output_path")
                .and_then(Value::as_str)
                .ok_or("Missing ARC output path")?;
            presets(tools, input, output).map(Value::String)
        }
        "rtl.finalize" | "rtl.final-path" => {
            let req: Finalize = serde_json::from_value(data).map_err(|e| e.to_string())?;
            let path = if op == "rtl.finalize" {
                req.run(tools)?
            } else {
                req.destination()?
            };
            serde_json::to_value(path).map_err(|e| e.to_string())
        }
        _ => Err(format!("Unsupported ARC step {op}")),
    }
}
