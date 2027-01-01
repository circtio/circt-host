use indexmap::IndexMap;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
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

pub const RELEASE: &str = "firtool-1.162.0";
pub const BYTECODE: &[u8] = b"ML\xefR";

// The verify pipeline is fixed. Keep the exact input digest so changes to
// names and locations cannot alias an earlier result after serialization.
#[derive(Hash, PartialEq, Eq)]
struct VerifyKey {
    path: PathBuf,
    tool: Stamp,
    input: [u8; 32],
}

#[derive(Default)]
struct Verified {
    entries: IndexMap<VerifyKey, Arc<[u8]>>,
    bytes: usize,
}

impl Verified {
    const LIMIT: usize = 128;
    const MAX_BYTES: usize = 16 * 1024 * 1024;

    fn lock() -> MutexGuard<'static, Self> {
        static CACHE: OnceLock<Mutex<Verified>> = OnceLock::new();
        CACHE
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn get(&mut self, key: &VerifyKey) -> Option<Arc<[u8]>> {
        let idx = self.entries.get_index_of(key)?;
        self.entries.move_index(idx, self.entries.len() - 1);
        self.entries.last().map(|(_, code)| Arc::clone(code))
    }

    fn insert(&mut self, key: VerifyKey, code: Arc<[u8]>) {
        // Another caller may have completed the same verification meanwhile.
        if self.entries.contains_key(&key) {
            return;
        }
        while self.entries.len() >= Self::LIMIT || self.bytes + code.len() > Self::MAX_BYTES {
            let (_, oldest) = self.entries.shift_remove_index(0).unwrap();
            self.bytes -= oldest.len();
        }
        self.bytes += code.len();
        self.entries.insert(key, code);
    }
}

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
        Self::checked_tool(name).map(|(path, _)| path)
    }

    fn checked_tool(name: &str) -> Result<(PathBuf, Stamp), String> {
        let path = std::path::absolute(Self::find(name)?).map_err(|e| e.to_string())?;
        // Check inode, size and nanosecond change times even on a hit.
        let identity = stamp(&path)?;
        let checked = VERSIONS.get_or_init(Tools::default);
        if checked.lock().unwrap_or_else(|e| e.into_inner()).get(&path) == Some(&identity) {
            return Ok((path, identity));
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
        Ok((path, identity))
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
        let input = Sha256::digest(data).into();
        let (path, tool) = Self::checked_tool("circt-opt")?;
        let key = VerifyKey { path, tool, input };
        // Never hold the cache lock across compiler execution or large copies.
        let cached = Verified::lock().get(&key);
        if let Some(code) = cached {
            return Ok(code.to_vec());
        }
        let code = Self::run(
            Command::new(&key.path).args(["--mlir-disable-threading", "--emit-bytecode"]),
            data,
        )
        .map_err(|e| format!("CIRCT verification failed ({RELEASE})\n{e}"))?;
        if stamp(&key.path)? != tool {
            return Err("circt-opt changed during verification".into());
        }
        if !code.starts_with(BYTECODE) {
            return Err("CIRCT verification produced no bytecode".into());
        }
        let code = if data.starts_with(BYTECODE) {
            data.to_vec()
        } else {
            code
        };
        if code.len() <= Verified::MAX_BYTES {
            let entry = Arc::from(code.as_slice());
            Verified::lock().insert(key, entry);
        }
        Ok(code)
    }

    pub fn restore_firrtl_attributes(&self, input: &[u8]) -> Result<Vec<u8>, String> {
        let restored = self.host("firrtl-attributes", &["--emit-bytecode"], input)?;
        self.print_with_locations(&restored)
    }

    /// Keep both operation and port locations across worker transformations.
    /// The worker's ordinary text response lacks HW port locations.
    pub(crate) fn print_with_locations(&self, bytecode: &[u8]) -> Result<Vec<u8>, String> {
        if !bytecode.starts_with(BYTECODE) {
            return Err("Expected bytecode from an updated circt-host worker".into());
        }
        self.opt(
            bytecode,
            &["--mlir-print-debuginfo", "--mlir-disable-threading"],
        )
    }

    pub fn lower(&self, source: &[u8], allow_latches: bool) -> Result<Vec<u8>, String> {
        let opt = Self::tool("circt-opt")?;
        let fir = Self::tool("firtool")?;
        // The pinned bundle type printer does not quote every legal field
        // name. Only the generic parser form lets us preserve those names
        // through FIRRTL dialect serialization. The worker repairs that syntax.
        let typed = source.starts_with(b"FIRRTL version 7.");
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
            let mut worker = self.worker_at("circt-worker", &opt)?;
            worker.arg("lower-firrtl");
            // The v7 typed format uses leaf-addressable interfaces at every
            // level. Preserve the v5 projection for existing circuit digests.
            if typed {
                worker.arg("--scalar-ports");
            }
            let hw = Self::run(&mut worker, &parsed)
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
            text = if typed {
                self.restore_firrtl_attributes(&text)?
            } else {
                // Keep archived FIRRTL 5.1 inputs byte-for-byte replayable.
                Self::run(
                    self.worker_at("circt-host", &opt)?.arg("firrtl-attributes"),
                    &text,
                )?
            };
        }
        if text.is_empty() {
            return Err("FIRRTL lowering produced no hardware".into());
        }
        Ok(text)
    }
}
