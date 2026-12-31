//! Mixed VHDL and Verilog staging, shared by all clients. GHDL is optional
//! and is invoked only for VHDL input. Staging never replaces an RTL source.
mod config;
use crate::{escape, ToolOutput};
pub(crate) use config::absolute;
mod ghdl;
mod rewrite;

use circt_raise::Result;
pub use config::{resolve, Config, File, Request, Target};
pub use ghdl::Ghdl;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))
}
fn write(path: &Path, contents: &str) -> Result<()> {
    fs::write(path, contents).map_err(|e| format!("Cannot write {}: {e}", path.display()))
}
fn mkdir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|e| format!("Cannot create {}: {e}", path.display()))
}

pub fn stage(req: &Request) -> Result<Value> {
    let config = resolve(req)?;
    let dir = absolute(&req.out_dir)?.join(".mixed_import");
    let root = dir.join("pure_verilog");
    let generated = root.join("generated_vhdl");
    let entry = dir.join("pure_verilog_entry.v");
    if dir.is_symlink() || root.is_symlink() || entry.is_symlink() {
        return Err("Refusing to replace a symlink in the mixed source workspace".into());
    }
    if root.is_dir() {
        let dest = fs::canonicalize(&root).map_err(|e| e.to_string())?;
        for file in &config.all_files {
            let source = fs::canonicalize(&file.path).map_err(|e| e.to_string())?;
            if file.path.starts_with(&root) || source.starts_with(&dest) {
                return Err("Mixed source tree overlaps staging directory".into());
            }
        }
        fs::remove_dir_all(&root).map_err(|e| format!("Cannot refresh {}: {e}", root.display()))?;
    }
    mkdir(&generated)?;
    mkdir(&config.vhdl_workdir)?;
    let analysis_commands = ghdl::analyze(&config)?;
    let inputs: HashSet<_> = config.vhdl_files.iter().map(|f| f.path.clone()).collect();
    let mut expansion = rewrite::Expansion::default();
    let mut outputs = vec![];
    let mut generated_files = vec![];
    let mut top_file = config.top.file.clone();
    if !inputs.is_empty() {
        let entities = rewrite::entities(&config.vhdl_files)?;
        let targets = if !config.vhdl_synth_targets.is_empty() {
            config.vhdl_synth_targets.clone()
        } else if config.top.language == "vhdl" {
            vec![Target {
                entity: config.top.name.clone(),
                library: config.top.library.clone(),
                source_path: Some(config.top.file.clone()),
                ..Default::default()
            }]
        } else {
            entities
                .values()
                .map(|meta| Target {
                    entity: meta.entity.clone(),
                    library: meta.library.clone(),
                    source_path: Some(meta.source_path.clone()),
                    ..Default::default()
                })
                .collect()
        };
        expansion = rewrite::expand(&targets, &config.verilog_files, &entities)?;
        for target in &expansion.targets {
            let name = target.module_name.as_ref().unwrap_or(&target.entity);
            if name.contains(['/', '\\', '\n', '\r']) || name.is_empty() {
                return Err(format!("Invalid VHDL module name {name:?}"));
            }
            let path = generated.join(format!("{name}.v"));
            let extra_args = config
                .vhdl_synth_args
                .iter()
                .chain(&target.extra_args)
                .cloned()
                .collect();
            let ghdl = Ghdl::for_config(&config, target.library.clone(), extra_args);
            let synth = ghdl.synthesize(&target.entity, &path)?;
            if !synth.success {
                return Err(format!(
                    "VHDL synth->Verilog failed.\nCommand: {}\n{}",
                    synth.command, synth.stderr
                ));
            }
            let source =
                rewrite::postprocess(&synth.stdout, &target.entity, target.module_name.as_deref())?;
            let source = rewrite::restore(&source, &path, &inputs)?;
            write(&path, &source)?;
            if config.top.language == "vhdl" && name.eq_ignore_ascii_case(&config.top.name) {
                top_file = path.clone()
            }
            generated_files.push(json!({"path":path,"language":"verilog","generated":true,"origin_kind":"source_vhdl_generated",
                "original_source_path":target.source_path,"primary_module_name":name,"source_entity":target.entity,
                "declared_modules":rewrite::modules(&source)}));
            outputs.push(json!({"entity":target.entity,"module_name":name,"library":ghdl.library(),"standard":config.vhdl_standard,
                "workdir":config.vhdl_workdir,"extra_args":ghdl.extra_args,"source_path":target.source_path,"output_path":path,"command":synth.command}));
        }
    }
    let mut files = rewrite::stage_files(
        &config.verilog_files,
        &root,
        &config.source_root,
        &expansion.rewrite_plan,
        &expansion.input_defaults,
    )?;
    if config.top.language == "verilog" {
        for source in &files {
            if source["original_source_path"] == json!(config.top.file) {
                top_file = source["path"]
                    .as_str()
                    .ok_or("Missing top source path")?
                    .into();
                break;
            }
        }
    }
    files.extend(generated_files);
    if files.is_empty() {
        return Err("Mixed import found no Verilog sources to stage after VHDL conversion".into());
    }
    let mut text = "// Auto-generated by rhdl import --mode mixed\n".to_owned();
    for file in &files {
        let path = file["path"]
            .as_str()
            .ok_or("Missing source path")?
            .replace('\\', "/")
            .replace('"', "\\\"");
        if path.contains(['\n', '\r']) {
            return Err("Invalid line break in HDL path".into());
        }
        text.push_str(&format!("\x60include \"{path}\"\n"));
    }
    write(&entry, &text)?;
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let plan = (!inputs.is_empty()).then_some(expansion.rewrite_plan);
    Ok(json!({
        "pure_verilog_root":root,"pure_verilog_entry_path":entry,"staged_verilog_path":entry,
        "top_name":config.top.name,"tool_args":config.tool_args,
        "provenance":{
            "manifest_path":config.manifest_path,"autoscan_root":config.autoscan_root,
            "top_name":config.top.name,"top_language":config.top.language,"top_file":top_file,
            "source_files":config.all_files,"pure_verilog_root":root,"pure_verilog_entry_path":entry,
            "pure_verilog_files":files,"specialization_rewrite_plan":plan,
            "vhdl_analysis_commands":analysis_commands,"vhdl_synth_outputs":outputs,"staging_entry_path":entry
        }
    }))
}

fn field<T: serde::de::DeserializeOwned>(value: &Value, key: &str) -> Result<T> {
    serde_json::from_value(value[key].clone())
        .map_err(|e| format!("Invalid mixed source {key}: {e}"))
}

// The granular operations allow CLI reports and editor previews to use the
// same normalization as complete mixed-language builds.
pub fn request(op: &str, payload: Value) -> Result<Value> {
    match op {
        "import.ghdl_analyze" | "import.ghdl_synth" => {
            let ghdl: Ghdl = serde_json::from_value(payload.clone()).map_err(|e| e.to_string())?;
            if op == "import.ghdl_analyze" {
                Ok(json!(
                    ghdl.analyze(&field::<PathBuf>(&payload, "vhdl_path")?)?
                ))
            } else {
                Ok(json!(ghdl.synthesize(
                    &field::<String>(&payload, "entity")?,
                    &field::<PathBuf>(&payload, "out_path")?
                )?))
            }
        }
        "import.mixed" | "import.mixed_config" => {
            let req: Request = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            if op == "import.mixed" {
                stage(&req)
            } else {
                Ok(json!(resolve(&req)?))
            }
        }
        "import.mixed.modules" => Ok(json!(rewrite::modules(&field::<String>(
            &payload, "source"
        )?))),
        "import.mixed.inspect" => Ok(json!(rewrite::entities(&field::<Vec<File>>(
            &payload,
            "vhdl_files"
        )?)?)),
        "import.mixed.generic" => Ok(json!(rewrite::generic_value(&field::<String>(
            &payload, "value"
        )?))),
        "import.mixed.postprocess" => {
            let path: PathBuf = field(&payload, "out_path")?;
            let entity: String = field(&payload, "entity")?;
            if !entity.is_empty() && path.is_file() {
                write(
                    &path,
                    &rewrite::postprocess(&read(&path)?, &entity, payload["module_name"].as_str())?,
                )?;
            }
            Ok(Value::Null)
        }
        "import.mixed.specialize" => {
            let entities = rewrite::entities(&field::<Vec<File>>(&payload, "vhdl_files")?)?;
            Ok(json!(rewrite::expand(
                &field::<Vec<Target>>(&payload, "synth_targets")?,
                &field::<Vec<File>>(&payload, "verilog_files")?,
                &entities
            )?))
        }
        "import.mixed.rewrite" => Ok(json!(rewrite::specialize(
            field(&payload, "source")?,
            &field(&payload, "rewrite_plan")?
        )?)),
        "import.mixed.defaults" => Ok(json!(rewrite::defaults(
            field(&payload, "source")?,
            &field(&payload, "input_defaults")?
        )?)),
        "import.mixed.stage_files" => Ok(json!(rewrite::stage_files(
            &field::<Vec<File>>(&payload, "verilog_files")?,
            &field::<PathBuf>(&payload, "pure_verilog_root")?,
            &field::<PathBuf>(&payload, "source_root")?,
            &field(&payload, "specialization_rewrites")?,
            &field(&payload, "input_defaults")?
        )?)),
        _ => Err(format!("Unsupported mixed import operation {op}")),
    }
}
