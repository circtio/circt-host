//! Resolve manifests independently of CLI or SDK conventions.
use super::*;
use std::path::Component;

#[derive(Debug, Default, Deserialize)]
pub struct Request {
    pub input: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
    pub top: Option<String>,
    pub out_dir: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct File {
    pub path: PathBuf,
    #[serde(default)]
    pub language: String,
    pub library: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Target {
    pub entity: String,
    pub library: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Top {
    pub name: String,
    pub file: PathBuf,
    pub library: Option<String>,
    pub language: String,
}

#[derive(Debug, Serialize)]
pub struct Config {
    pub top: Top,
    pub all_files: Vec<File>,
    pub verilog_files: Vec<File>,
    pub vhdl_files: Vec<File>,
    pub tool_args: Vec<String>,
    pub vhdl_standard: String,
    pub vhdl_workdir: PathBuf,
    pub vhdl_analyze_args: Vec<String>,
    pub vhdl_synth_args: Vec<String>,
    pub vhdl_synth_targets: Vec<Target>,
    pub source_root: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub autoscan_root: Option<PathBuf>,
}

pub fn absolute(path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for c in std::path::absolute(path)
        .map_err(|e| e.to_string())?
        .components()
    {
        if c == Component::ParentDir {
            clean.pop();
        } else {
            clean.push(c)
        }
    }
    Ok(clean)
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn language(spec: Option<&str>, path: &Path) -> Result<String> {
    match spec.unwrap_or_default().trim().to_ascii_lowercase().as_str(){
        "verilog"=>Ok("verilog".into()),"vhdl"=>Ok("vhdl".into()),
        _=>match extension(path).as_str(){
            "v"|"sv"|"vh"=>Ok("verilog".into()),
            "vhd"|"vhdl"=>Ok("vhdl".into()),
            _=>Err(format!("Cannot infer source language for {}. Supported extensions: .v, .sv, .vh, .vhd, .vhdl",path.display()))
        }
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}
fn library(value: &Value) -> Option<String> {
    text(value).map(str::to_owned)
}

fn common_root(files: &[File]) -> Result<PathBuf> {
    let mut common = files
        .first()
        .and_then(|f| f.path.parent())
        .ok_or("Mixed import requires at least one source path")?
        .to_owned();
    for input in &files[1..] {
        while !input.path.starts_with(&common) {
            if !common.pop() {
                return Err("Missing common source directory".into());
            }
        }
    }
    Ok(common)
}

fn targets(data: &Value) -> Result<Vec<Target>> {
    if data.is_null() {
        return Ok(vec![]);
    }
    data.as_array()
        .ok_or("Mixed import vhdl.synth_targets must be an array")?
        .iter()
        .map(|v| {
            if v.is_string() {
                let name =
                    text(v).ok_or("Mixed import vhdl.synth_targets entries must not be empty")?;
                Ok(Target {
                    entity: name.into(),
                    ..Default::default()
                })
            } else if v.is_object() {
                let name = text(&v["entity"])
                    .or_else(|| text(&v["name"]))
                    .ok_or("Mixed import vhdl.synth_targets entry requires entity/name")?;
                Ok(Target {
                    entity: name.into(),
                    library: library(&v["library"]),
                    source_path: text(&v["source_path"])
                        .map(|s| absolute(Path::new(s)))
                        .transpose()?,
                    ..Default::default()
                })
            } else {
                Err("Mixed import vhdl.synth_targets entries must be string/symbol/hash".into())
            }
        })
        .collect()
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        _ => v.to_string(),
    }
}

fn args(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().map(scalar).collect()
}

fn from_manifest(path: &Path, workdir: PathBuf) -> Result<Config> {
    if !path.is_file() {
        return Err(format!("Manifest file not found: {}", path.display()));
    }
    let path = absolute(path)?;
    let root = path.parent().ok_or("Missing mixed manifest directory")?;
    let contents = read(&path)?;
    let parse_error = |e: String| format!("Failed to parse manifest {}: {e}", path.display());
    let raw: Value = match extension(&path).as_str() {
        "json" => serde_json::from_str(&contents).map_err(|e| parse_error(e.to_string()))?,
        "yml" | "yaml" => {
            serde_yaml_ng::from_str(&contents).map_err(|e| parse_error(e.to_string()))?
        }
        other => {
            return Err(format!(
                "Unsupported manifest extension '.{other}'. Expected one of: .yml, .yaml, .json"
            ))
        }
    };
    if !raw.is_object() {
        return Err(format!(
            "Mixed import manifest must decode to a mapping/hash: {}",
            path.display()
        ));
    }
    if scalar(&raw["version"]) != "1" {
        return Err(format!(
            "Mixed import manifest version must be 1 (got {})",
            raw["version"]
        ));
    }
    let top = &raw["top"];
    let name = text(&top["name"]).ok_or("Mixed import manifest top.name is required")?;
    let path_top = text(&top["file"]).ok_or("Mixed import manifest top.file is required")?;
    let file = absolute(&root.join(path_top))?;
    if !file.is_file() {
        return Err(format!("Top source file not found: {}", file.display()));
    }
    let top = Top {
        name: name.into(),
        language: language(text(&top["language"]), &file)?,
        file,
        library: library(&top["library"]),
    };
    let mut all_files = vec![];
    for entry in raw["files"].as_array().into_iter().flatten() {
        let file = text(&entry["path"]).ok_or("Mixed import file entry requires path")?;
        let path = absolute(&root.join(file))?;
        if !path.is_file() {
            return Err(format!(
                "Mixed import source file not found: {}",
                path.display()
            ));
        }
        all_files.push(File {
            language: language(text(&entry["language"]), &path)?,
            path,
            library: library(&entry["library"]),
        });
    }
    if all_files.is_empty() {
        return Err("Mixed import manifest requires at least one file entry under files".into());
    }
    if !all_files.iter().any(|f| f.path == top.file) {
        all_files.push(File {
            path: top.file.clone(),
            language: top.language.clone(),
            library: top.library.clone(),
        });
    }
    let mut tool_args = vec![];
    for dir in args(&raw["include_dirs"]) {
        tool_args.push(format!("-I{}", absolute(&root.join(dir))?.display()))
    }
    if !raw["defines"].is_null() {
        let values = raw["defines"]
            .as_object()
            .ok_or("Mixed import defines must be a key/value map")?;
        for (key, value) in values {
            let value = scalar(value);
            tool_args.push(if value.is_empty() {
                format!("-D{key}")
            } else {
                format!("-D{key}={value}")
            });
        }
    }
    let vhdl = &raw["vhdl"];
    let standard = if vhdl["standard"].is_null() {
        "08".into()
    } else {
        scalar(&vhdl["standard"])
    };
    let vhdl_workdir = text(&vhdl["workdir"])
        .map(|p| absolute(&root.join(p)))
        .transpose()?
        .unwrap_or(workdir);
    Ok(Config {
        top,
        tool_args,
        source_root: common_root(&all_files)?,
        all_files,
        verilog_files: vec![],
        vhdl_files: vec![],
        vhdl_standard: standard,
        vhdl_workdir,
        vhdl_analyze_args: args(&vhdl["analyze_args"]),
        vhdl_synth_args: args(&vhdl["synth_args"]),
        vhdl_synth_targets: targets(&vhdl["synth_targets"])?,
        manifest_path: Some(path),
        autoscan_root: None,
    })
}

fn scan(root: &Path, files: &mut Vec<File>) -> Result<()> {
    let paths = fs::read_dir(root).map_err(|e| e.to_string())?;
    for entry in paths {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            scan(&path, files)?;
        } else if path.is_file() {
            if let Ok(language) = language(None, &path) {
                files.push(File {
                    path,
                    language,
                    library: None,
                })
            }
        }
    }
    Ok(())
}

fn autoscan(req: &Request, workdir: PathBuf) -> Result<Config> {
    let input = req
        .input
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or("Mixed mode requires --manifest or --input")?;
    if !input.exists() {
        return Err(format!(
            "Mixed mode input path not found: {}",
            input.display()
        ));
    }
    if !input.is_file() {
        return Err("Mixed mode autoscan requires --input to be a file path".into());
    }
    let file = absolute(input)?;
    let language = language(None, &file)?;
    let root = file
        .parent()
        .ok_or("Missing mixed source directory")?
        .to_owned();
    let name = req
        .top
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            file.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
    let mut all_files = vec![];
    scan(&root, &mut all_files)?;
    all_files.sort_by(|a, b| a.path.cmp(&b.path));
    if all_files.is_empty() {
        return Err(format!(
            "Mixed mode autoscan found no source files under: {}",
            root.display()
        ));
    }
    Ok(Config {
        top: Top {
            name,
            file,
            library: None,
            language,
        },
        all_files,
        verilog_files: vec![],
        vhdl_files: vec![],
        tool_args: vec![],
        vhdl_standard: "08".into(),
        vhdl_workdir: workdir,
        vhdl_analyze_args: vec![],
        vhdl_synth_args: vec![],
        vhdl_synth_targets: vec![],
        source_root: root.clone(),
        manifest_path: None,
        autoscan_root: Some(root),
    })
}

pub fn resolve(req: &Request) -> Result<Config> {
    let workdir = req.out_dir.join(".mixed_import/ghdl_work");
    let mut config = if let Some(path) = req.manifest.as_ref().filter(|p| !p.as_os_str().is_empty())
    {
        from_manifest(path, workdir)?
    } else {
        autoscan(req, workdir)?
    };
    (config.verilog_files, config.vhdl_files) = config
        .all_files
        .iter()
        .cloned()
        .partition(|f| f.language == "verilog");
    Ok(config)
}
