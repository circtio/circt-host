use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::{env, fs};

type Stamp = (u64, u64, u64, i64, i64, i64, i64);
type Tools = Mutex<HashMap<PathBuf, Stamp>>;
static VERSIONS: OnceLock<Tools> = OnceLock::new();
fn stamp(path: &Path) -> Result<Stamp, String> {
    let s = path
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((
        s.dev(),
        s.ino(),
        s.size(),
        s.mtime(),
        s.mtime_nsec(),
        s.ctime(),
        s.ctime_nsec(),
    ))
}

pub const RELEASE: &str = "firtool-1.143.0";
pub const BYTECODE: &[u8] = b"ML\xefR";

// Keep in sync with the hold validator. A normal rejected circuit must never
// be silently recompiled with the relaxed latch pipeline.
const LATCH: &str = concat!(
    "--pass-pipeline=builtin.module(firrtl.circuit(",
    "firrtl.module(cse,firrtl-passive-wires,firrtl-drop-names{preserve-values=named},firrtl-lower-chirrtl),",
    "firrtl-infer-widths,firrtl-infer-resets,firrtl-drop-const,firrtl-lower-types{preserve-aggregate=1d-vec},",
    "firrtl.module(firrtl-expand-whens,firrtl-sfc-compat,canonicalize,firrtl-eliminate-wires,canonicalize,",
    "firrtl-merge-connections{aggressive-merging=true},firrtl-vectorization,canonicalize)),",
    "lower-firrtl-to-hw,canonicalize,cse,strip-om,strip-emit,symbol-dce)"
);

/// Location of isolated executables. Discover the pinned toolchain lazily so
/// construction, stored models and diagnostics work without an LLVM install.
#[derive(Clone, Debug)]
pub struct Toolchain {
    bin: PathBuf,
}

impl Toolchain {
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self { bin: bin.into() }
    }
    pub fn bin(&self) -> &Path {
        &self.bin
    }

    pub fn find(name: &str) -> Result<PathBuf, String> {
        let paths = env::var_os("PATH").unwrap_or_default();
        env::split_paths(&paths).filter(|x|!x.as_os_str().is_empty()).map(|path|path.join(name))
            .find(|file|file.metadata().is_ok_and(|s|s.is_file()&&s.permissions().mode()&0o111!=0)).ok_or_else(||format!("{name} (CIRCT {RELEASE}) is required for compilation. Install the pinned CIRCT tools and add bin to PATH."))
    }

    pub fn tool(name: &str) -> Result<PathBuf, String> {
        let path = Self::find(name)?;
        // Check inode, size and nanosecond change times even on a hit.
        let identity = stamp(&path)?;
        let checked = VERSIONS.get_or_init(Tools::default);
        if checked.lock().unwrap_or_else(|e| e.into_inner()).get(&path) == Some(&identity) {
            return Ok(path);
        }
        let output = Command::new(&path)
            .arg("--version")
            .output()
            .map_err(|e| format!("{name}: {e}"))?;
        let banner = String::from_utf8_lossy(&output.stdout);
        let release = banner
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("CIRCT ")?
                    .split_whitespace()
                    .next()
            })
            .unwrap_or("");
        if !output.status.success()
            || !(release == RELEASE
                || release
                    .strip_prefix(RELEASE)
                    .is_some_and(|s| s.starts_with('-')))
        {
            return Err(format!(
                "{name} requires CIRCT {RELEASE}, found {release} at {}",
                path.display()
            ));
        }
        if stamp(&path)? != identity {
            return Err(format!("{name} changed during version check"));
        }
        let mut cache = checked.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() > 128 {
            cache.clear();
        }
        cache.insert(path.clone(), identity);
        Ok(path)
    }

    pub fn worker(&self, name: &str) -> Result<Command, String> {
        let opt = Self::tool("circt-opt")?;
        self.worker_at(name, &opt)
    }

    fn worker_at(&self, name: &str, opt: &Path) -> Result<Command, String> {
        let root = fs::canonicalize(opt).map_err(|e| e.to_string())?;
        let lib = root
            .parent()
            .and_then(Path::parent)
            .ok_or("Missing CIRCT installation prefix")?
            .join("lib");
        let path = self.bin.join(name);
        if !path.is_file() {
            return Err(format!(
                "Missing compiler worker {} for {RELEASE}",
                path.display()
            ));
        }
        let mut cmd = Command::new(path);
        let key = if cfg!(target_os = "macos") {
            "DYLD_LIBRARY_PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        let old = env::var_os(key).unwrap_or_default();
        let paths = std::iter::once(lib)
            .chain(env::split_paths(&old).filter(|p| !p.as_os_str().is_empty()));
        cmd.env(key, env::join_paths(paths).map_err(|e| e.to_string())?);
        Ok(cmd)
    }

    /// Drain the child's output concurrently with its input. MLIR diagnostics
    /// can fill the pipe on a bad prefix before the whole request is consumed.
    pub fn capture(command: &mut Command, input: &[u8]) -> Result<std::process::Output, String> {
        let name = command.get_program().to_string_lossy().into_owned();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Cannot run {name}: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("Missing worker input")?;
        std::thread::scope(|scope| {
            let write = scope.spawn(move || stdin.write_all(input));
            let output = child
                .wait_with_output()
                .map_err(|e| format!("{name}: {e}"))?;
            let written = write.join().map_err(|_| "Compiler writer failed")?;
            if output.status.success() {
                written.map_err(|e| format!("Writing to {name}: {e}"))?;
            }
            Ok(output)
        })
    }

    pub fn run(command: &mut Command, input: &[u8]) -> Result<Vec<u8>, String> {
        let output = Self::capture(command, input)?;
        if !output.status.success() {
            let name = command.get_program().to_string_lossy();
            return Err(format!(
                "{name} failed ({RELEASE}, {})\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(output.stdout)
    }

    pub fn host(
        &self,
        cmd: &str,
        args: &[impl AsRef<OsStr>],
        data: &[u8],
    ) -> Result<Vec<u8>, String> {
        let name = match cmd {
            "lower-scf" | "materialize-initializers" => "circt-host-import",
            _ => "circt-host",
        };
        Self::run(self.worker(name)?.arg(cmd).args(args), data)
    }

    pub fn opt(&self, input: &[u8], args: &[&str]) -> Result<Vec<u8>, String> {
        Self::run(Command::new(Self::tool("circt-opt")?).args(args), input)
    }

    pub fn verify(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        let code = self
            .opt(data, &["--mlir-disable-threading", "--emit-bytecode"])
            .map_err(|e| format!("CIRCT verification failed ({RELEASE})\n{e}"))?;
        if !code.starts_with(BYTECODE) {
            return Err("CIRCT verification produced no bytecode".into());
        }
        Ok(if data.starts_with(BYTECODE) {
            data.to_vec()
        } else {
            code
        })
    }

    pub fn lower(&self, source: &[u8], allow_latches: bool) -> Result<Vec<u8>, String> {
        let opt = Self::tool("circt-opt")?;
        let fir = Self::tool("firtool")?;
        // The pinned bundle type printer does not quote every legal field
        // name. Only the generic parser form lets us preserve those names
        // through FIRRTL dialect serialization. The worker repairs that syntax.
        let escaped = source.contains(&b'$') || source.contains(&b'`');
        let format = if escaped {
            "--mlir-print-op-generic"
        } else {
            "--emit-bytecode"
        };
        let parsed = Self::run(
            Command::new(fir).args([
                "--format=fir",
                "--parse-only",
                format,
                "--mlir-print-debuginfo",
                "--mlir-disable-threading",
                "-o",
                "-",
                "-",
            ]),
            source,
        )
        .map_err(|e| format!("firtool FIRRTL lowering failed ({RELEASE})\n{e}"))?;
        if !escaped && !parsed.starts_with(BYTECODE) {
            return Err("firtool parser produced no bytecode".into());
        }
        let mut project = Command::new(&opt);
        project.args(["--mlir-disable-threading", "--mlir-print-debuginfo"]);
        let mut text = if allow_latches {
            let parsed = if escaped {
                Self::run(
                    self.worker_at("circt-worker", &opt)?.arg("quote-firrtl"),
                    &parsed,
                )?
            } else {
                parsed
            };
            Self::run(project.arg(LATCH), &parsed)?
        } else {
            let hw = Self::run(
                self.worker_at("circt-worker", &opt)?.arg("lower-firrtl"),
                &parsed,
            )
            .map_err(|e| format!("firtool FIRRTL lowering failed ({RELEASE})\n{e}"))?;
            if !hw.starts_with(BYTECODE) {
                return Err("FIRRTL worker produced no hardware bytecode".into());
            }
            Self::run(
                project.args(["--strip-om", "--strip-emit", "--symbol-dce"]),
                &hw,
            )?
        };
        if text
            .windows(b"circt_rb_".len())
            .any(|chunk| chunk == b"circt_rb_")
        {
            text = Self::run(
                self.worker_at("circt-host", &opt)?.arg("firrtl-attributes"),
                &text,
            )?;
        }
        if text.is_empty() {
            return Err("FIRRTL lowering produced no hardware".into());
        }
        Ok(text)
    }
}
