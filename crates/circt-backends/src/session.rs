//! Optional adapter for trusted native simulator libraries. A session owns
//! one worker thread for its full lifetime. No backend pointer crosses a
//! thread boundary, even for a thread-affine JIT or concurrent C callers.
use super::{design::Res, model::Model};
use libloading::Library;
use num_bigint::{BigInt, Sign};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::thread::{self, JoinHandle};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Poke(String, Value),
    Peek(String),
    Expect(String, Value),
    Evaluate,
    Commit,
    Reset,
    Step(Vec<String>),
}
// RHDP v1 permits widths through 2^20 and decimal literals of at most
// that many digits. Never size an allocation from an unchecked ABI result.
const MAX_WIDTH: u64 = 1 << 20;
type BackendKind = unsafe extern "C" fn() -> u32;
type GetCaps = unsafe extern "C" fn(*const c_void, *mut u32) -> c_int;
type MemoryIndex = unsafe extern "C" fn(*const c_void, *const c_char) -> c_int;
type PokeWord = unsafe extern "C" fn(*mut c_void, *const c_char, c_uint, u64) -> c_int;
type PeekWord = unsafe extern "C" fn(*const c_void, *const c_char, c_uint, *mut u64) -> c_int;
struct Words {
    poke: PokeWord,
    peek: PeekWord,
}
type Create = unsafe extern "C" fn(*const c_char, usize, c_uint, *mut *mut c_char) -> *mut c_void;
type Destroy = unsafe extern "C" fn(*mut c_void);
type Free = unsafe extern "C" fn(*mut c_char);
type Signal =
    unsafe extern "C" fn(*mut c_void, c_uint, *const c_char, c_uint, u64, *mut u64) -> c_int;
type Execute =
    unsafe extern "C" fn(*mut c_void, c_uint, u64, u64, *mut u64, *mut *mut c_char) -> c_int;

struct Runtime {
    context: NonNull<c_void>,
    destroy: Destroy,
    free: Free,
    signal: Signal,
    words: Option<Words>,
    exec: Execute,
    inputs: HashSet<String>,
    cycle: u64,
    backend: String,
    library: Library,
}
impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: created once by sim_create, destroyed once before dlclose.
        unsafe { (self.destroy)(self.context.as_ptr()) }
    }
}
unsafe fn diagnostic(raw: *mut c_char, free: Free) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: the backend owns a NUL-terminated message until sim_free_error.
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    unsafe { free(raw) };
    Some(text)
}
fn number(value: &Value) -> Res<BigInt> {
    let token = match value {
        Value::String(s) => s.as_str(),
        Value::Number(n) => n.as_str(),
        _ => return Err("Expected an integer or decimal string".into()),
    };
    let digits = token.strip_prefix('-').unwrap_or(token);
    if digits.is_empty()
        || digits.len() > MAX_WIDTH as usize
        || !digits.bytes().all(|c| c.is_ascii_digit())
    {
        return Err("Invalid decimal integer for simulator signal".into());
    }
    token
        .parse()
        .map_err(|_| "Invalid decimal integer for simulator signal".into())
}
impl Runtime {
    // All three Rust runtimes share the same plan and entry point names.
    // In particular, an uncompiled compiler runtime silently reports zeros
    // if opened as an interpreter. Check the provider before executing events.
    fn check_provider(&self) -> Res<()> {
        // SAFETY: the trusted library and simulator context are live. Only the
        // optional kind or capabilities function is called, never the markers.
        let kind = unsafe {
            if let Ok(kind) = self.library.get::<BackendKind>(b"sim_backend_kind") {
                kind()
            } else {
                // Legacy JIT and interpreter have identical capabilities.
                // Flag 4 meant RUNNER there and COMPILE in the compiler.
                const GENERATED_CODE: u32 = 1 << 5;
                let jit = self
                    .library
                    .get::<MemoryIndex>(b"jit_sim_get_memory_idx")
                    .is_ok();
                let ir = self
                    .library
                    .get::<MemoryIndex>(b"ir_sim_get_memory_idx")
                    .is_ok();
                let get = self
                    .library
                    .get::<GetCaps>(b"sim_get_caps")
                    .map_err(|e| format!("Missing runtime capabilities: {e}"))?;
                let mut flags = 0;
                if get(self.context.as_ptr(), &mut flags) != 1 {
                    return Err("Cannot read runtime capabilities".into());
                }
                match (ir, jit, flags & GENERATED_CODE != 0) {
                    (true, false, false) => 1,
                    (false, true, false) => 2,
                    (true, false, true) => 3,
                    _ => return Err(format!("Unrecognized legacy runtime for {}", self.backend)),
                }
            }
        };
        let name = match kind {
            1 => "interpreter",
            2 => "jit",
            3 => "compiler",
            _ => "unknown",
        };
        if name != self.backend {
            return Err(format!(
                "Expected {} runtime, found {name} (provider {kind})",
                self.backend
            ));
        }
        Ok(())
    }
    // SAFETY: Session::open requires a trusted library implementing this ABI.
    unsafe fn open(model: &Model, library: Option<&Path>) -> Res<Self> {
        let backend = model.manifest["backend"]
            .as_str()
            .ok_or("Missing backend")?;
        let rust = matches!(backend, "interpreter" | "jit" | "compiler");
        let (path, plan) = if rust {
            let path =
                library.ok_or("An interpreter, JIT or compiler runtime library is required")?;
            let bytes = std::fs::read(&model.path).map_err(|e| e.to_string())?;
            if super::check_plan(&bytes)? != model.manifest["model_id"] {
                return Err("Rust plan model ID mismatch".into());
            }
            (path, bytes)
        } else {
            if !matches!(backend, "arcilator" | "verilator") || library.is_some() {
                return Err(
                    "Expected a standalone RTL model and no separate runtime library".into(),
                );
            }
            (model.path.as_path(), vec![])
        };
        let path = path
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let lib = unsafe { Library::new(&path) }.map_err(|e| e.to_string())?;
        macro_rules! symbol {
            ($name:literal,$ty:ty) => {
                *unsafe { lib.get::<$ty>($name) }.map_err(|e| e.to_string())?
            };
        }
        let create = symbol!(b"sim_create", Create);
        let destroy = symbol!(b"sim_destroy", Destroy);
        let free = symbol!(b"sim_free_error", Free);
        let signal = symbol!(b"sim_signal", Signal);
        // Older standalone models only exported the scalar API. All new
        // models with a wide port must provide both word operations.
        let wide = model.manifest["ports"].as_array().is_some_and(|ports| {
            ports
                .iter()
                .any(|p| p["width"].as_u64().is_some_and(|w| w > 64))
        });
        let words = if rust || wide {
            Some(Words {
                poke: symbol!(b"sim_poke_word_by_name", PokeWord),
                peek: symbol!(b"sim_peek_word_by_name", PeekWord),
            })
        } else {
            None
        };
        let exec = symbol!(b"sim_exec", Execute);
        let inputs = model.manifest["ports"]
            .as_array()
            .ok_or("Missing model ports")?
            .iter()
            .filter(|p| p["direction"] == "in")
            .map(|p| p["name"].as_str().map(str::to_owned).ok_or("Invalid port"))
            .collect::<Result<_, _>>()?;
        let mut err = ptr::null_mut();
        // SAFETY: the plan is immutable and valid for the entire constructor.
        // The backend owns all necessary data after returning.
        let raw = unsafe { create(plan.as_ptr().cast(), plan.len(), 14, &mut err) };
        let failure = unsafe { diagnostic(err, free) };
        let context = NonNull::new(raw)
            .ok_or_else(|| failure.unwrap_or_else(|| "Cannot create simulator".into()))?;
        let mut runtime = Self {
            context,
            destroy,
            free,
            signal,
            words,
            exec,
            inputs,
            cycle: 0,
            backend: backend.into(),
            library: lib,
        };
        if rust {
            runtime.check_provider()?;
        }
        if backend == "compiler" {
            runtime.execute(9)?;
        }
        Ok(runtime)
    }
    fn signal(&mut self, name: &str, value: Option<BigInt>) -> Res<BigInt> {
        if value.is_some() && !self.inputs.contains(name) {
            return Err(format!("Cannot drive {name}"));
        }
        let key = CString::new(name).map_err(|_| "Invalid signal name")?;
        let key = key.as_ptr();
        let mut out = 0;
        let ctx = self.context.as_ptr();
        // SAFETY: the context and CString stay live for every call. The
        // width operation on Rust backends also covers
        // internal probes, which do not occur in the public port manifest.
        if unsafe { (self.signal)(ctx, 0, key, 0, 0, &mut out) } != 1 || out == 0 {
            return Err(format!("Unknown signal {name}"));
        }
        let width = if self.words.is_some() {
            let mut width = 0;
            if unsafe { (self.signal)(ctx, 6, key, 0, 0, &mut width) } != 1
                || !(1..=MAX_WIDTH).contains(&width)
            {
                return Err(format!("Invalid runtime width for {name}"));
            }
            width
        } else {
            64
        };
        let rejected = || format!("Backend rejected signal {name}");
        if let Some(value) = value {
            // Two's-complement truncation, including sign extension for
            // negative drives, happens at the actual design width.
            let data = if value.sign() == Sign::Minus || value.bits() > width {
                value & ((BigInt::from(1u8) << width as usize) - 1u8)
            } else {
                value
            };
            let mut digits = data.iter_u64_digits();
            if width <= 64 {
                if unsafe {
                    (self.signal)(ctx, 3, key, 0, digits.next().unwrap_or_default(), &mut out)
                } != 1
                {
                    return Err(rejected());
                }
            } else {
                let words = self.words.as_ref().ok_or_else(rejected)?;
                // Write high zero words too: a short drive must clear the
                // upper bits of a previously wider value.
                for i in 0..width.div_ceil(64) as u32 {
                    if unsafe { (words.poke)(ctx, key, i, digits.next().unwrap_or_default()) } != 1
                    {
                        return Err(rejected());
                    }
                }
            }
            return Ok(BigInt::default());
        }
        if width <= 64 {
            if unsafe { (self.signal)(ctx, 2, key, 0, 0, &mut out) } != 1 {
                return Err(rejected());
            }
            return Ok(out.into());
        }
        let words = self.words.as_ref().ok_or_else(rejected)?;
        let count = width.div_ceil(64) as u32;
        let mut bytes = Vec::with_capacity(count as usize * 8);
        for i in 0..count {
            let mut value = 0;
            if unsafe { (words.peek)(ctx, key, i, &mut value) } != 1 {
                return Err(rejected());
            }
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        Ok(BigInt::from_bytes_le(Sign::Plus, &bytes))
    }
    fn execute(&mut self, op: u32) -> Res<()> {
        let mut out = 0;
        let mut error = ptr::null_mut();
        // SAFETY: a single worker owns the context. These operations have
        // no other input arguments and both output pointers are valid.
        let ok = unsafe { (self.exec)(self.context.as_ptr(), op, 0, 0, &mut out, &mut error) };
        let why = unsafe { diagnostic(error, self.free) };
        if ok != 1 {
            return Err(why.unwrap_or_else(|| format!("{} rejected operation {op}", self.backend)));
        }
        match op {
            1 => self.cycle += 1,
            5 => self.cycle = 0,
            _ => (),
        }
        Ok(())
    }
    fn run(&mut self, events: Vec<Event>) -> Res<Vec<String>> {
        let mut values = Vec::new();
        for event in events {
            match event {
                Event::Poke(name, n) => {
                    self.signal(&name, Some(number(&n)?))?;
                }
                Event::Peek(name) => values.push(self.signal(&name, None)?.to_string()),
                Event::Expect(name, n) => {
                    let expected = number(&n)?;
                    let actual = self.signal(&name, None)?;
                    if actual != expected {
                        return Err(format!(
                            "{} cycle={} {name} expected={expected} actual={actual}",
                            self.backend, self.cycle
                        ));
                    }
                }
                Event::Evaluate => self.execute(0)?,
                Event::Commit => self.execute(1)?,
                Event::Reset => self.execute(5)?,
                Event::Step(clocks) => {
                    if clocks.is_empty() {
                        return Err("At least one clock is required".into());
                    }
                    for v in [0, 1] {
                        for pin in &clocks {
                            self.signal(pin, Some(v.into()))?;
                        }
                        self.execute(v as u32)?;
                    }
                }
            }
        }
        Ok(values)
    }
}

type Request = (Vec<Event>, SyncSender<Res<Vec<String>>>);
pub struct Session {
    sender: Option<SyncSender<Request>>,
    worker: Option<JoinHandle<()>>,
}
impl Session {
    /// Load an already compiled model. No tools, worker directory, or Ruby
    /// runtime are needed to open an interpreter or standalone RTL artifact.
    /// # Safety
    /// The model directory and library must be trusted, immutable, and
    /// provide the matching simulator ABI. The library path is required for
    /// a Rust backend and must be omitted for a standalone RTL model.
    pub unsafe fn open(
        dir: &Path,
        target: &str,
        backend: &str,
        library: Option<PathBuf>,
    ) -> Res<Self> {
        if target.starts_with("wasm") {
            return Err("A WebAssembly model needs a WASM runtime".into());
        }
        let model = Model::load(dir, target, Some(backend), None)?;
        let (ready, starting) = sync_channel(1);
        let (sender, requests) = sync_channel::<Request>(0);
        let worker = thread::Builder::new()
            .name("circt-sim".into())
            .spawn(move || {
                // SAFETY: see Session::open. The runtime is never sent elsewhere.
                let mut sim = match unsafe { Runtime::open(&model, library.as_deref()) } {
                    Ok(sim) => sim,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return;
                }
                for (events, reply) in requests {
                    let _ = reply.send(sim.run(events));
                }
            })
            .map_err(|e| e.to_string())?;
        let session = Self {
            sender: Some(sender),
            worker: Some(worker),
        };
        starting.recv().map_err(|_| "Simulator startup failed")??;
        Ok(session)
    }
    pub fn run(&self, events: Vec<Event>) -> Res<Vec<String>> {
        let (reply, results) = sync_channel(1);
        self.sender
            .as_ref()
            .unwrap()
            .send((events, reply))
            .map_err(|_| "Simulator stopped")?;
        results.recv().map_err(|_| "Simulator stopped")?
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
