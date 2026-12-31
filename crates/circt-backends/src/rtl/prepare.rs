//! File-based ARC staging for board builds and compiler diagnostics. Artifacts
//! keep stable numbers even when a caller requests only a subset of passes.
use super::{
    commands::{shell_join, Stage},
    normalize, steps, stubs, write, Result, Toolchain,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

const STEPS: &[&str] = &[
    "strip_dbg",
    "normalize_core",
    "flatten",
    "canonicalize",
    "to_arc",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepare {
    mlir_path: PathBuf,
    work_dir: PathBuf,
    #[serde(default = "default_name")]
    base_name: String,
    top: Option<String>,
    #[serde(default)]
    strict: bool,
    #[serde(default)]
    extern_modules: Vec<String>,
    #[serde(default)]
    stub_modules: Vec<stubs::Stub>,
    cleanup_mode: Option<String>,
    #[serde(default)]
    stage_index_offset: u32,
    include: Option<Vec<String>>,
}

fn default_name() -> String {
    "import".to_owned()
}
pub(super) fn mode(value: Option<&str>) -> Result<&str> {
    match value.unwrap_or("semantic") {
        mode@("semantic"|"llhd_only"|"syntax_only")=>Ok(mode),
        mode=>Err(format!("Unsupported ARC input cleanup mode {mode:?}. Use :semantic, :llhd_only, or :syntax_only."))
    }
}

pub(super) fn include(values: Option<&[String]>, arcilator: bool) -> Result<Vec<String>> {
    let Some(values) = values else {
        return Ok(STEPS
            .iter()
            .map(|s| s.to_string())
            .filter(|s| !arcilator || s != "to_arc")
            .collect());
    };
    values
        .iter()
        .map(|s| {
            let step = if s == "cannonicalize" {
                "canonicalize"
            } else {
                s.as_str()
            };
            if !STEPS.contains(&step) {
                return Err(format!(
                    "Unsupported ARC prep include step {step:?}. Use any of: {}",
                    STEPS.join(", ")
                ));
            }
            if arcilator && step == "to_arc" {
                return Err("Arcilator requires HW/Seq input".into());
            }
            Ok(step.to_owned())
        })
        .collect()
}

struct Normalized {
    text: String,
    stage: Stage,
    modules: Vec<String>,
}

impl Prepare {
    fn artifact(&self, step: u32, suffix: &str) -> Result<String> {
        let number = self
            .stage_index_offset
            .checked_add(step)
            .ok_or("ARC step index out of range")?;
        let path = self
            .work_dir
            .join(format!("{number:02}.{}.{suffix}", self.base_name));
        let same_source = path == self.mlir_path
            || (path.exists()
                && fs::canonicalize(&path).is_ok_and(|artifact| {
                    fs::canonicalize(&self.mlir_path).is_ok_and(|source| source == artifact)
                }));
        if same_source {
            return Err(format!(
                "ARC artifact would overwrite its source {}",
                path.display()
            ));
        }
        steps::ensure_output(&path)?;
        path.into_os_string()
            .into_string()
            .map_err(|_| "Non-UTF-8 ARC artifact path".into())
    }

    fn normalize(
        &self,
        tools: &Toolchain,
        input: &str,
        text: String,
        output: &str,
        mode: &str,
    ) -> Result<Normalized> {
        let (text, stage) = if mode == "syntax_only" {
            let stage = steps::syntax(tools, input, output, !self.stub_modules.is_empty())?;
            if !stage.success {
                return Ok(Normalized {
                    text: String::new(),
                    stage,
                    modules: Vec::new(),
                });
            }
            (normalize::read(tools, Path::new(output))?, stage)
        } else {
            let mut passes = Vec::new();
            let (text, more) = if self.stub_modules.is_empty() {
                normalize::normalize_text(tools, Path::new(input), text, &[])?
            } else {
                // Remove unsupported bodies before asking LLHD to lower them.
                let stubbed = stubs::apply(tools, &text, &self.stub_modules)?;
                passes.push("stub-modules".into());
                let tmp =
                    tempfile::NamedTempFile::new_in(&self.work_dir).map_err(|e| e.to_string())?;
                write(tmp.path(), &stubbed)?;
                normalize::normalize_text(tools, tmp.path(), stubbed, &[])?
            };
            passes.extend(more);
            let mut stage = Stage::completed("circt-normalize", output);
            stage.passes = Some(passes);
            (text, stage)
        };
        let summary = normalize::summary(tools, &text)?;
        if let Some(kind) = summary.llhd {
            return Err(format!(
                "CIRCT core normalization left unsupported LLHD operations: {kind}"
            ));
        }
        if self.strict {
            if let Some(top) = &self.top {
                if !summary.modules.contains(top) {
                    return Err(format!("Unknown HW top @{top}"));
                }
            }
            // External declarations remain typed. A caller that supplied an
            // allowlist may require every black box to be accounted for.
            if !self.extern_modules.is_empty() {
                if let Some(ext) = summary
                    .externals
                    .iter()
                    .find(|e| !self.extern_modules.contains(e))
                {
                    return Err(format!("Unexpected external module @{ext}"));
                }
            }
        }
        if mode != "syntax_only" {
            write(Path::new(output), &text)?
        }
        Ok(Normalized {
            text,
            stage,
            modules: summary.modules,
        })
    }

    fn run(self, tools: &Toolchain, arcilator: bool) -> Result<Value> {
        let mode = mode(self.cleanup_mode.as_deref())?;
        let include = include(self.include.as_deref(), arcilator)?;
        let enabled = |s: &str| include.iter().any(|step| step == s);
        if self.base_name.is_empty()
            || self.base_name.contains(['/', '\\', '\0'])
            || matches!(self.base_name.as_str(), "." | "..")
        {
            return Err("ARC base name must be one filename component".into());
        }
        let source = self.artifact(1, "input.core.mlir")?;
        let stripped = self.artifact(2, "dbg_stripped.core.mlir")?;
        let normalized = self.artifact(3, "prepared.normalized.core.mlir")?;
        let hwseq = self.artifact(4, "hwseq.mlir")?;
        let flat = self.artifact(5, "flattened.hwseq.mlir")?;
        let clean = self.artifact(6, "flattened.cleaned.hwseq.mlir")?;
        let arc = self.artifact(7, "arc.mlir")?;
        let mut text = normalize::read(tools, &self.mlir_path)?;
        fs::create_dir_all(&self.work_dir)
            .map_err(|e| format!("{}: {e}", self.work_dir.display()))?;
        write(Path::new(&source), &text)?;
        let mut current = source.as_str();
        if enabled("strip_dbg") {
            text = steps::strip(&text);
            write(Path::new(&stripped), &text)?;
            current = &stripped;
        }
        let Normalized {
            text,
            stage: normalize,
            modules,
        } = if enabled("normalize_core") {
            match self.normalize(tools, current, text, &normalized, mode) {
                Ok(result) => result,
                Err(error) => {
                    let mut stage = Stage::failed("circt-opt", &normalized, error);
                    stage.command = Some(shell_join(&steps::syntax_args(current, None)));
                    Normalized {
                        text: String::new(),
                        stage,
                        modules: Vec::new(),
                    }
                }
            }
        } else {
            let modules = normalize::summary(tools, &text)?.modules;
            Normalized {
                text,
                stage: Stage::skipped("circt-normalize", &normalized),
                modules,
            }
        };
        if normalize.success && normalize.skipped.is_none() {
            write(Path::new(&hwseq), &text)?;
            current = &hwseq;
        }
        // The compiler request transports paths and diagnostics. A large
        // system's assembly is already staged and need not cross the ABI as JSON.
        drop(text);
        let transformed = normalize.success.then_some(current);
        let mut current = current.to_owned();
        let mut success = normalize.success;
        let mut step = |kind: &str, output: &str| -> Result<Stage> {
            if !success || !enabled(kind) {
                return Ok(Stage::skipped("circt-opt", output));
            }
            let args = steps::command(kind, &current, output, &self.work_dir, &self.base_name)?;
            let stage = Stage::run(&args, output);
            success = stage.success;
            if success {
                current = output.to_owned()
            }
            Ok(stage)
        };
        let flatten = step("flatten", &flat)?;
        let cleanup = step("canonicalize", &clean)?;
        let convert = step("to_arc", &arc)?;
        let written = |stage: &Stage| stage.success && stage.skipped.is_none();
        let mut transform = json!({"success":normalize.success,"transformed_modules":modules,"unsupported_modules":[]});
        if normalize.skipped.is_some() {
            transform["skipped"] = true.into()
        }
        transform["output_path"] = transformed.into();
        let mut result = json!({
            "success":success,"import":null,"normalize":normalize,
            "flatten":flatten,"flatten_cleanup":cleanup,"canonicalize":cleanup,"arc":convert,
            "core_mlir_path":self.mlir_path,"source_mlir_path":source,
            "dbg_stripped_mlir_path":enabled("strip_dbg").then_some(stripped),
            "normalized_core_mlir_path":enabled("normalize_core").then_some(normalized),
            "hwseq_mlir_path":enabled("normalize_core").then_some(hwseq),
            "flattened_hwseq_mlir_path":written(&flatten).then_some(flat),
            "flattened_cleaned_hwseq_mlir_path":written(&cleanup).then_some(clean),
            "arc_mlir_path":written(&convert).then_some(arc),
            "transformed_modules":modules,"unsupported_modules":[],"include_steps":include,
        });
        result["transform"] = transform;
        if arcilator {
            let input = if success {
                let path = steps::preferred(&result).ok_or("No HW/Seq input for Arcilator")?;
                Some(steps::presets(
                    tools,
                    path,
                    &self.artifact(7, "arcilator.hwseq.mlir")?,
                )?)
            } else {
                None
            };
            result["arcilator_input_mlir_path"] = input.into()
        }
        Ok(result)
    }
}

pub(super) fn request(tools: &Toolchain, op: &str, data: Value) -> Result<Value> {
    let request: Prepare = serde_json::from_value(data)
        .map_err(|e| format!("Invalid ARC preparation request: {e}"))?;
    request.run(tools, op == "rtl.prepare-arcilator")
}
