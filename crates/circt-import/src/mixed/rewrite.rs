//! Source-level edits at the GHDL / SystemVerilog boundary. Use a byte-length
//! preserving mask for all offset calculations. Never rewrite strings or
//! comments, including attribution retained from the input files.
use super::*;
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};

macro_rules! pattern {
    ($literal:literal) => {{
        static REGEX: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        REGEX.get_or_init(|| Regex::new($literal).expect("static HDL syntax pattern"))
    }};
}

type Defaults = IndexMap<String, String>;
type Named = IndexMap<String, Defaults>;

#[derive(Debug, Serialize)]
pub struct Entity {
    pub entity: String,
    pub library: Option<String>,
    pub source_path: PathBuf,
    pub generic_names: Vec<String>,
    pub input_defaults: Defaults,
}

#[derive(Debug, Default, Serialize)]
pub struct Expansion {
    pub targets: Vec<Target>,
    pub rewrite_plan: Named,
    pub input_defaults: Named,
}

fn code_mask(text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for token in pattern!(r#"(?s)//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*""#).find_iter(text) {
        bytes[token.range()].fill(b' ');
    }
    String::from_utf8(bytes).expect("only complete UTF-8 spans replaced")
}

pub fn modules(source: &str) -> Vec<String> {
    let code = code_mask(source);
    pattern!(r"\bmodule\s+([A-Za-z_][A-Za-z0-9_$]*)")
        .captures_iter(&code)
        .map(|c| c[1].to_owned())
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

// Return the index just past the matching close parenthesis.
fn close(text: &str, open: usize) -> Result<usize> {
    let mut depth = 0;
    for (i, &b) in text.as_bytes().iter().enumerate().skip(open) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i + 1);
                }
            }
            _ => (),
        }
    }
    Err("Unbalanced parentheses in HDL source".into())
}

fn port_defaults(body: &str) -> Result<Defaults> {
    let mut defaults = Defaults::new();
    let Some(header) = pattern!(r"(?i)\bport\s*\(").find(body) else {
        return Ok(defaults);
    };
    let end = close(body, header.end() - 1)?;
    let clause = pattern!(
        r"(?is)^\s*(?:signal\s+)?([\w,\s]+?)\s*:\s*(?:in\s+)?(?:std_u?logic|bit)(?:_vector\s*\(.*?\))?\s*:=\s*(.*?)\s*$"
    );
    for part in body[header.end()..end - 1].split(';') {
        let Some(c) = clause.captures(part) else {
            continue;
        };
        let value = if let Some(v) = pattern!(r"^'([01])'$").captures(&c[2]) {
            format!("1'b{}", &v[1])
        } else if let Some(v) = pattern!(r"(?i)^\(\s*others\s*=>\s*'([01])'\s*\)$").captures(&c[2])
        {
            format!("'{}", &v[1])
        } else if let Some(v) = pattern!(r#"^"([01_]+)"$"#).captures(&c[2]) {
            format!("{}'b{}", v[1].replace('_', "").len(), &v[1])
        } else {
            continue;
        };
        for port in c[1].split(',') {
            defaults.insert(port.trim().into(), value.clone());
        }
    }
    Ok(defaults)
}

fn generic_names(body: &str) -> Result<Vec<String>> {
    let Some(header) = pattern!(r"(?i)\bgeneric\s*\(").find(body) else {
        return Ok(vec![]);
    };
    let end = close(body, header.end() - 1)?;
    Ok(body[header.end()..end - 1]
        .split(';')
        .filter_map(|clause| clause.split(':').next())
        .flat_map(|names| names.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}

pub fn entities(files: &[File]) -> Result<IndexMap<String, Entity>> {
    let mut found = IndexMap::new();
    for file in files {
        if !file.path.is_file() {
            continue;
        }
        let text = read(&file.path)?;
        let text = pattern!(r"--[^\n]*").replace_all(&text, "");
        let start = pattern!(r"(?i)\bentity\s+([A-Za-z_][A-Za-z0-9_]*)\s+is\b");
        for declaration in start.captures_iter(&text) {
            let name = &declaration[1];
            let after = &text[declaration.get(0).unwrap().end()..];
            let end = Regex::new(&format!(
                r"(?i)\bend(?:\s+entity)?(?:\s+{})?\s*;",
                regex::escape(name)
            ))
            .map_err(|e| e.to_string())?;
            let Some(end) = end.find(after) else { continue };
            let body = &after[..end.start()];
            found.entry(name.to_ascii_lowercase()).or_insert(Entity {
                entity: name.into(),
                library: file.library.clone(),
                source_path: file.path.clone(),
                generic_names: generic_names(body)?,
                input_defaults: port_defaults(body)?,
            });
        }
    }
    Ok(found)
}

pub fn generic_value(value: &str) -> String {
    let value = value.trim();
    if let Some(c) =
        pattern!(r"(?i)^\d+'(?:h([0-9a-f_]+)|o([0-7_]+)|b([01xz_]+)|d([0-9_]+))$").captures(value)
    {
        for (i, base) in [(1, 'X'), (2, 'O'), (3, 'B')] {
            if let Some(n) = c.get(i) {
                return format!("{base}\"{}\"", n.as_str().replace('_', ""));
            }
        }
        return c[4].replace('_', "");
    }
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value)
        .to_owned()
}

fn parameter_key(params: &[String]) -> String {
    params
        .iter()
        .map(|v| generic_value(v))
        .collect::<Vec<_>>()
        .join("\x1f")
}

fn overrides(params: &[String], generics: &[String]) -> Vec<(String, String)> {
    if params.iter().any(|p| p.starts_with('.')) {
        params
            .iter()
            .filter_map(|p| {
                let c = pattern!(r"(?s)^\.\s*([A-Za-z_][A-Za-z0-9_]*)\s*\((.*)\)$").captures(p)?;
                Some((c[1].into(), generic_value(&c[2])))
            })
            .collect()
    } else {
        generics
            .iter()
            .zip(params)
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(k, v)| (k.clone(), generic_value(v)))
            .collect()
    }
}

fn arguments(source: &str, mask: &str) -> Vec<String> {
    let mut values = vec![];
    let mut depth = 0;
    let mut start = 0;
    for (i, c) in mask.bytes().enumerate() {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                values.push(source[start..i].trim().into());
                start = i + 1;
            }
            _ => (),
        }
    }
    let value = source[start..].trim();
    if !value.is_empty() {
        values.push(value.into())
    }
    values
}

struct Call {
    name: String,
    start: usize,
    end: usize,
    instance: String,
    params: Vec<String>,
}

// Discover all call sites once per file. Strings may contain commas and
// parentheses but their original text is required for generic arguments.
fn calls(source: &str) -> Result<Vec<Call>> {
    let mask = code_mask(source);
    let mut calls = vec![];
    let mut cursor = 0;
    let header = pattern!(r"\b([A-Za-z_][A-Za-z0-9_$]*)\s*#\s*\(");
    let instance = pattern!(r"^\s*([A-Za-z_][A-Za-z0-9_$]*)\s*\(");
    while let Some(c) = header.captures_at(&mask, cursor) {
        let whole = c.get(0).unwrap();
        let end = close(&mask, whole.end() - 1)?;
        cursor = end;
        let Some(id) = instance.captures(&mask[end..]) else {
            continue;
        };
        let params = arguments(&source[whole.end()..end - 1], &mask[whole.end()..end - 1]);
        calls.push(Call {
            name: c[1].to_ascii_lowercase(),
            start: whole.start(),
            end: end + id.get(0).unwrap().end() - 1,
            instance: id[1].to_owned(),
            params,
        });
    }
    Ok(calls)
}

pub fn expand(
    targets: &[Target],
    verilog: &[File],
    entities: &IndexMap<String, Entity>,
) -> Result<Expansion> {
    let mut refs = HashMap::<String, Vec<Call>>::new();
    for file in verilog.iter().filter(|f| f.path.is_file()) {
        for call in calls(&read(&file.path)?)? {
            refs.entry(call.name.clone()).or_default().push(call)
        }
    }
    let mut out = Expansion::default();
    let mut seen = HashSet::new();
    for target in targets {
        let name = &target.entity;
        let key = name.to_ascii_lowercase();
        let metadata = entities.get(&key);
        let generics = metadata.map_or(&[][..], |e| e.generic_names.as_slice());
        let source_path = target
            .source_path
            .clone()
            .or_else(|| metadata.map(|e| e.source_path.clone()));
        let mut variants = vec![];
        for call in refs.get(&key).into_iter().flatten() {
            let values = overrides(&call.params, generics);
            if values.is_empty() {
                continue;
            }
            // Keep generated identifiers stable across compiler versions.
            let signature = values
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("\x1f");
            let hash = format!("{:x}", Sha1::digest(signature.as_bytes()));
            let module = format!("{name}__vhdl_{}", &hash[..12]);
            out.rewrite_plan
                .entry(key.clone())
                .or_default()
                .insert(parameter_key(&call.params), module.clone());
            variants.push(Target {
                entity: name.clone(),
                library: target.library.clone(),
                source_path: source_path.clone(),
                module_name: Some(module),
                extra_args: values.iter().map(|(k, v)| format!("-g{k}={v}")).collect(),
            });
        }
        if variants.is_empty() {
            variants.push(Target {
                source_path,
                ..target.clone()
            })
        }
        for variant in variants {
            let unique = (
                key.clone(),
                variant.module_name.clone(),
                variant.extra_args.clone(),
                variant.library.clone(),
            );
            if seen.insert(unique) {
                if let Some(meta) = metadata.filter(|e| !e.input_defaults.is_empty()) {
                    out.input_defaults.insert(
                        variant.module_name.as_ref().unwrap_or(name).clone(),
                        meta.input_defaults.clone(),
                    );
                }
                out.targets.push(variant);
            }
        }
    }
    Ok(out)
}

pub fn specialize(mut source: String, plan: &Named) -> Result<String> {
    if plan.is_empty() {
        return Ok(source);
    }
    for call in calls(&source)?.into_iter().rev() {
        let Some(module) = plan
            .get(&call.name)
            .and_then(|p| p.get(&parameter_key(&call.params)))
        else {
            continue;
        };
        let range = call.start..call.end;
        let lines = source[range.clone()].matches('\n').count();
        source.replace_range(
            range,
            &format!("{module} {}{}", call.instance, "\n".repeat(lines)),
        );
    }
    Ok(source)
}

pub fn defaults(source: String, defaults: &Named) -> Result<String> {
    if defaults.is_empty() {
        return Ok(source);
    }
    let mask = code_mask(&source);
    let names = defaults
        .keys()
        .map(|key| regex::escape(key))
        .collect::<Vec<_>>()
        .join("|");
    let header = Regex::new(&format!(r"\b({names})\s+[\w$]+\s*\(")).map_err(|e| e.to_string())?;
    let mut out = String::new();
    let mut cursor = 0;
    while let Some(c) = header.captures_at(&mask, cursor) {
        let open = c.get(0).unwrap().end() - 1;
        let end = close(&mask, open)?;
        let args = mask[open + 1..end - 1].trim();
        out.push_str(&source[cursor..end - 1]);
        if (args.is_empty() || args.starts_with('.')) && !pattern!(r"\.\s*\*").is_match(args) {
            let connected: HashSet<_> = pattern!(r"\.\s*([\w$]+)")
                .captures_iter(args)
                .map(|c| c[1].to_owned())
                .collect();
            let missing = defaults[&c[1]]
                .iter()
                .filter(|(key, _)| !connected.contains(*key))
                .map(|(k, v)| format!(".{k}({v})"))
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                if !args.is_empty() && !args.ends_with(',') {
                    out.push_str(", ")
                }
                out.push_str(&missing.join(", "));
            }
        }
        out.push(')');
        cursor = end;
    }
    out.push_str(&source[cursor..]);
    Ok(out)
}

pub fn postprocess(text: &str, entity: &str, name: Option<&str>) -> Result<String> {
    let primary = name.filter(|n| !n.is_empty()).unwrap_or(entity);
    let mut source = text.to_owned();
    if primary != entity {
        let header = Regex::new(&format!(r"(?i)\bmodule\s+{}\b", regex::escape(entity)))
            .map_err(|e| e.to_string())?;
        if let Some(m) = header.find(&code_mask(text)) {
            source.replace_range(m.range(), &format!("module {primary}"))
        }
    }
    let suffix = format!("{:x}", Sha1::digest(primary.as_bytes()));
    let mut rename = HashMap::new();
    for helper in modules(&source).into_iter().filter(|n| n != primary) {
        rename.insert(helper.clone(), format!("{helper}__{}", &suffix[..8]));
    }
    let mask = code_mask(&source);
    let words = pattern!(r"\b[A-Za-z_][A-Za-z0-9_$]*");
    if words.find_iter(&mask).any(|m| m.as_str() == "do") {
        let used: HashSet<_> = words.find_iter(&mask).map(|m| m.as_str()).collect();
        let mut key = "do_o".to_owned();
        let mut n = 0;
        while used.contains(key.as_str()) {
            n += 1;
            key = format!("do_o_{n}")
        }
        rename.insert("do".into(), key);
    }
    if rename.is_empty() {
        return Ok(source);
    }
    let mut result = String::new();
    let mut cursor = 0;
    for m in words.find_iter(&mask) {
        if let Some(name) = rename.get(m.as_str()) {
            result.push_str(&source[cursor..m.start()]);
            result.push_str(name);
            cursor = m.end();
        }
    }
    result.push_str(&source[cursor..]);
    Ok(result)
}

fn directive(file: &Path, line: usize) -> Result<String> {
    let path = file.to_string_lossy();
    if path.contains(['\n', '\r']) {
        return Err("Invalid line break in HDL path".into());
    }
    let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\x60line {line} \"{escaped}\" 0\n"))
}

// GHDL marks the next statement with a VHDL path. Never adopt a path
// outside the analyzed input set. Unmarked lines retain a stable identity.
pub fn restore(source: &str, path: &Path, inputs: &HashSet<PathBuf>) -> Result<String> {
    let generated =
        Path::new("generated_vhdl").join(path.file_name().ok_or("Missing generated file name")?);
    let mut out = directive(&generated, 1)?;
    let mut origin = None;
    for (i, line) in source.split_inclusive('\n').enumerate() {
        if let Some((file, line_number)) = origin.take() {
            out.push_str(&directive(file, line_number)?);
            out.push_str(line);
            out.push_str(&directive(&generated, i + 2)?);
        } else {
            out.push_str(line);
            if let Some(marker) =
                pattern!(r"^\s*/\*\s+(.+):([1-9]\d*):\d+\s*\*/\s*$").captures(line)
            {
                let file = Path::new(marker.get(1).unwrap().as_str());
                if inputs.contains(file) {
                    origin = Some((
                        file,
                        marker[2].parse().map_err(|_| "Invalid GHDL location")?,
                    ));
                }
            }
        }
    }
    Ok(out)
}

pub fn stage_files(
    files: &[File],
    dest: &Path,
    source_root: &Path,
    rewrites: &Named,
    inputs: &Named,
) -> Result<Vec<Value>> {
    let root = config::absolute(source_root)?;
    let mut entries = vec![];
    for file in files {
        let path = config::absolute(&file.path)?;
        let relative = path
            .strip_prefix(&root)
            .or_else(|_| path.strip_prefix("/"))
            .map_err(|e| e.to_string())?;
        let staged = dest.join(relative);
        if let Some(parent) = staged.parent() {
            mkdir(parent)?
        }
        let source = defaults(specialize(read(&path)?, rewrites)?, inputs)?;
        write(&staged, &(directive(&path, 1)? + &source))?;
        entries.push(json!({"path":staged,"language":"verilog","generated":false,"origin_kind":"source_verilog",
            "original_source_path":path,"declared_modules":modules(&source)}));
    }
    Ok(entries)
}
