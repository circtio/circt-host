//! Immutable model ABI v1. Only compilation requires a pinned compiler.
//! Loading from a trusted directory checks metadata, target and payloads
//! before opening a runtime. It never rebuilds or repairs a corrupt hit.
use super::{design::*, plan::*, rtl, Toolchain, RELEASE};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

pub const MODEL_ABI: u32 = 1;
pub const LOWERING: &str = env!("CIRCTIO_LOWERING");
const COMPACT: [&str; 4] = ["--canonicalize", "--cse", "--canonicalize", "--cse"];

pub fn optimize(tools: &Toolchain, input: &[u8]) -> Res<Vec<u8>> {
    let mut flags = vec!["--mlir-disable-threading", "--mlir-print-debuginfo"];
    flags.extend(COMPACT);
    tools
        .opt(input, &flags)
        .map_err(|e| format!("Rust lowering circt-opt failed\n{e}"))
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub backend: String,
    pub target: String,
    pub cache: Option<PathBuf>,
    #[serde(default)]
    pub debug: bool,
    #[serde(default)]
    pub files: Map<String, Value>,
    #[serde(default)]
    pub options: Map<String, Value>,
}
impl Build {
    pub fn new(backend: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
            target: target.into(),
            ..Self::default()
        }
    }
}

/// A backend specifies the material inputs before looking up an artifact.
/// The compiler supplies a private work tree and publishes atomically only
/// after the backend returns a complete, regular output file.
pub trait Backend {
    fn recipe(&self, design: &Design, build: &Build) -> Res<Recipe>;
    fn compile(
        &self,
        design: &Design,
        build: &Build,
        work: &Path,
        output: &Path,
        key: &str,
    ) -> Res<()>;
}
pub struct Recipe {
    pub file: String,
    pub tools: Map<String, Value>,
    pub options: Map<String, Value>,
    pub capabilities: Vec<String>,
}
pub fn lowering_digest(tools: &Toolchain) -> Res<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(LOWERING);
    hash.update(read_worker(&tools.bin().join("circt-host"))?);
    Ok(format!("{:x}", hash.finalize()))
}
fn read_worker(path: &Path) -> Res<Vec<u8>> {
    fs::read(path).map_err(|e| format!("Cannot read CIRCT worker {}: {e}", path.display()))
}
struct Rust;
impl Backend for Rust {
    fn recipe(&self, design: &Design, build: &Build) -> Res<Recipe> {
        if build.target == "wasm32-unknown-unknown" && build.backend == "jit" {
            return Err("jit does not support WebAssembly".into());
        }
        let mut options = Map::new();
        for (key, val) in &build.options {
            if key != "optimize" || !val.is_boolean() {
                return Err(format!("Unknown or invalid Rust build option {key}"));
            }
            if val == true {
                options.insert("optimize".into(), true.into());
                options.insert("passes".into(), json!(COMPACT));
            }
        }
        // Browser plans ship with the repository. Bind their identity to
        // the lowering sources (including worker code and locked crates),
        // never to local compiler flags, checkout paths or Mach-O vs ELF.
        // Native caches also detect a worker replaced in place.
        let lowering = if build.target == "wasm32-unknown-unknown" {
            LOWERING.to_owned()
        } else {
            lowering_digest(design.tools())?
        };
        let tools = Map::from_iter([
            ("plan".into(), PLAN_VERSION.into()),
            ("lowering".into(), lowering.into()),
        ]);
        Ok(Recipe {
            file: "model.rhdp".into(),
            tools,
            options,
            capabilities: vec!["internal_probes".into(), "signals".into(), "trace".into()],
        })
    }
    fn compile(
        &self,
        design: &Design,
        build: &Build,
        _work: &Path,
        output: &Path,
        key: &str,
    ) -> Res<()> {
        let optimized;
        let input = if build.options.get("optimize").is_some_and(|v| v == true) {
            let text = optimize(design.tools(), &design.projected()?)?;
            optimized = Design::from_mlir(design.tools(), &text, Some(design.top()))?;
            &optimized
        } else {
            design
        };
        fs::write(output, input.plan(key)?).map_err(io)
    }
}
// Rust triples and Ruby platform strings name the same native library in
// different ways. Reject foreign targets before probing a tool or caching
// a shared object under an impossible platform label.
const HOST_TARGET: &str = env!("CIRCTIO_TARGET");

fn host_target(target: &str) -> bool {
    if target == "native" || target == HOST_TARGET {
        return true;
    }
    let Some((arch, platform)) = target.split_once('-') else {
        return false;
    };
    if arch != env::consts::ARCH && !(cfg!(target_arch = "aarch64") && arch == "arm64") {
        return false;
    }
    if cfg!(target_os = "linux") {
        return platform == "linux"
            || (platform == "linux-gnu" && cfg!(target_env = "gnu"))
            || (platform == "linux-musl" && cfg!(target_env = "musl"));
    }
    if cfg!(target_os = "macos") {
        return platform.strip_prefix("darwin").is_some_and(|release| {
            release.is_empty()
                || release
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        });
    }
    false
}

struct Rtl;
impl Backend for Rtl {
    fn recipe(&self, design: &Design, build: &Build) -> Res<Recipe> {
        if !host_target(&build.target) {
            return Err(format!(
                "Unsupported RTL: {HOST_TARGET} cannot cross-compile for {}",
                build.target
            ));
        }
        if !build.options.is_empty() {
            return Err("Unsupported RTL: Invalid native RTL options".into());
        }
        let mut tools = rtl::tools(design, &build.backend)?;
        tools.insert("core".into(), LOWERING.into());
        tools.insert("host_target".into(), HOST_TARGET.into());
        // Ruby loads macOS bundles and Linux shared objects through dlopen.
        let file = if cfg!(target_os = "macos") {
            "model.bundle"
        } else {
            "model.so"
        };
        Ok(Recipe {
            file: file.into(),
            tools,
            options: Map::new(),
            capabilities: vec!["signals".into()],
        })
    }
    fn compile(
        &self,
        design: &Design,
        build: &Build,
        work: &Path,
        output: &Path,
        _key: &str,
    ) -> Res<()> {
        rtl::build(design, &build.backend, work, output)
    }
}
fn io(e: std::io::Error) -> String {
    format!("Model storage: {e}")
}
fn encoded(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("JSON value")
}
fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && !matches!(s, "manifest.json" | "sources.json")
        && s.bytes()
            .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'.' | b'_' | b'-'))
}
fn read(path: &Path) -> Res<Vec<u8>> {
    if !path.symlink_metadata().map_err(io)?.is_file() {
        return Err(format!("Model must be a regular file: {}", path.display()));
    }
    fs::read(path).map_err(io)
}
fn root(build: &Build) -> Res<PathBuf> {
    if let Some(p) = &build.cache {
        return Ok(p.clone());
    }
    let home = env::var_os("XDG_CACHE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
        .ok_or("Set a model cache directory")?;
    Ok(home.join("rhdl/models"))
}
impl Design {
    pub fn build_model(&self, build: &Build) -> Res<Model> {
        match build.backend.as_str() {
            "interpreter" | "jit" | "compiler" => self.build_with(build, &Rust),
            "verilator" | "arcilator" => self.build_with(build, &Rtl),
            name => Err(format!("Unknown simulator backend {name}")),
        }
    }
    pub fn build_with(&self, b: &Build, backend: &dyn Backend) -> Res<Model> {
        self.executable()?;
        if b.target.is_empty() || b.backend.is_empty() {
            return Err("Missing simulator target or backend".into());
        }
        let mut recipe = backend.recipe(self, b)?;
        let file = &recipe.file;
        if !valid_name(file) {
            return Err("Invalid model file".into());
        }
        recipe.capabilities.sort();
        recipe.capabilities.dedup();
        let debug = if b.debug {
            Some(encoded(&self.source_map(&b.files)?))
        } else {
            None
        };
        let source_digest = debug.as_deref().map(digest);
        let identity = json!({"file":file,"tools":recipe.tools,"options":recipe.options,"capabilities":recipe.capabilities,"source_files":source_digest});
        let id = self.model_key(
            &b.backend,
            &b.target,
            MODEL_ABI,
            identity.as_object().unwrap(),
        )?;
        let root = root(b)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .map_err(io)?;
        let dir = root.join(&id);
        let lock = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join(format!("{id}.lock")))
            .map_err(io)?;
        lock.lock().map_err(io)?;
        if !dir.try_exists().map_err(io)? {
            let stage = tempfile::Builder::new()
                .prefix("build-")
                .tempdir_in(&root)
                .map_err(io)?;
            let output = stage.path().join(file);
            {
                let work = tempfile::Builder::new()
                    .prefix("work-")
                    .tempdir_in(&root)
                    .map_err(io)?;
                backend.compile(self, b, work.path(), &output, &id)?;
            }
            let sha = digest(&read(&output)?);
            let mut manifest = json!({
                "backend":b.backend,"abi":MODEL_ABI,"target":b.target,"tools":recipe.tools,
                "options":recipe.options,"circt":RELEASE,"capabilities":recipe.capabilities,
                "model_id":id,"profile":PROFILE,"top":self.top(),"fingerprint":self.fingerprint(),
                "mlir_sha256":digest(self.mlir()),"ports":self.interface(),"file":file,"sha256":sha
            });
            if let Some(map) = debug {
                fs::write(stage.path().join("sources.json"), map).map_err(io)?;
                manifest["source_sha256"] = json!(source_digest);
            }
            manifest["manifest_sha256"] = Value::String(digest(&encoded(&manifest)));
            let mut data = fs::File::create(stage.path().join("manifest.json")).map_err(io)?;
            serde_json::to_writer_pretty(&mut data, &manifest).map_err(|e| e.to_string())?;
            data.write_all(b"\n").map_err(io)?;
            fs::rename(stage.path(), &dir).map_err(io)?;
        }
        let model = Model::load(&dir, &b.target, Some(&b.backend), Some(&id))?;
        if model.manifest["fingerprint"] != self.fingerprint()
            || model.manifest["top"] != self.top()
            || model.manifest["file"] != file.as_str()
        {
            return Err("Wrong design returned by backend".into());
        }
        Ok(model)
    }
}

#[derive(Debug)]
pub struct Model {
    pub path: PathBuf,
    pub manifest: Value,
}
impl Model {
    pub fn directory(&self) -> &Path {
        self.path.parent().expect("path has a parent")
    }
    pub fn load(dir: &Path, target: &str, backend: Option<&str>, id: Option<&str>) -> Res<Self> {
        if !dir.symlink_metadata().map_err(io)?.is_dir() {
            return Err("Expected a model directory".into());
        }
        let mut manifest: Value = serde_json::from_slice(&read(&dir.join("manifest.json"))?)
            .map_err(|e| format!("Invalid model manifest: {e}"))?;
        let checksum = manifest
            .as_object_mut()
            .and_then(|m| m.shift_remove("manifest_sha256"))
            .ok_or("Missing manifest digest")?;
        if checksum != digest(&encoded(&manifest)) {
            return Err("Manifest digest mismatch".into());
        }
        manifest["manifest_sha256"] = checksum;
        if manifest["abi"] != MODEL_ABI {
            return Err("Incompatible model ABI".into());
        }
        if manifest["target"] != target {
            return Err("Incompatible model target".into());
        }
        if matches!(
            manifest["backend"].as_str(),
            Some("arcilator" | "verilator")
        ) && (!host_target(target)
            || manifest["tools"]
                .get("host_target")
                .is_some_and(|t| t != HOST_TARGET))
        {
            return Err("Incompatible RTL library platform".into());
        }
        if backend.is_some_and(|b| manifest["backend"] != b) {
            return Err("Wrong model backend".into());
        }
        if id.is_some_and(|id| manifest["model_id"] != id) {
            return Err("Stale model identity".into());
        }
        let file = manifest["file"]
            .as_str()
            .filter(|s| valid_name(s))
            .ok_or("Invalid model file")?;
        let path = dir.join(file);
        let payload = read(&path)?;
        if manifest["sha256"] != digest(&payload) {
            return Err("Model digest mismatch".into());
        }
        if file.ends_with(".rhdp") && manifest["model_id"] != check_plan(&payload)? {
            return Err("Rust plan model ID mismatch".into());
        }
        if let Some(checksum) = manifest.get("source_sha256") {
            if *checksum != digest(&read(&dir.join("sources.json"))?) {
                return Err("Source map digest mismatch".into());
            }
        }
        Ok(Self { path, manifest })
    }
}
