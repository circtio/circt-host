//! No native pointer is a public handle. A request holds its context alive
//! even if another thread releases the original handle while the call runs.
use circt_core::{Context, Design, Input, Session};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, OnceLock};

pub const CIRCTIO_ABI: u32 = 1;
pub const CIRCTIO_MLIR: u32 = 1;
pub const CIRCTIO_FIRRTL: u32 = 2;
pub const CIRCTIO_BUILDER: u32 = 3;
pub const CIRCTIO_ALLOW_LATCHES: u32 = 1;

enum Entry {
    Context(Context),
    Session(Session),
    Design(Box<Design>),
    Reply { status: i32, bytes: Vec<u8> },
}
#[derive(Default)]
struct Registry {
    next: u64,
    entries: HashMap<u64, Arc<Entry>>,
}

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    static STATE: OnceLock<Mutex<Registry>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(Registry::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn insert(entry: Entry) -> u64 {
    let mut table = registry();
    let Some(id) = table.next.checked_add(1) else {
        return 0;
    };
    table.next = id;
    table.entries.insert(id, Arc::new(entry));
    id
}

fn get(id: u64) -> Option<Arc<Entry>> {
    registry().entries.get(&id).cloned()
}

fn error(stage: &str, message: &str) -> u64 {
    let bytes = serde_json::json!({"severity":"error","stage":stage,"message":message})
        .to_string()
        .into_bytes();
    insert(Entry::Reply { status: 1, bytes })
}

fn reply(stage: &str, call: impl FnOnce() -> Result<Vec<u8>, String>) -> u64 {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(Ok(bytes)) => insert(Entry::Reply { status: 0, bytes }),
        Ok(Err(message)) => error(stage, &message),
        Err(_) => error(stage, "Internal compiler panic"),
    }
}

// SAFETY: callers must keep non-empty input ranges valid and immutable for
// the duration of the API call. Null is accepted only for empty slices.
unsafe fn input<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    if ptr.is_null() || len > isize::MAX as usize {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}

#[no_mangle]
pub extern "C" fn circtio_abi_version() -> u32 {
    CIRCTIO_ABI
}

/// Infer the result width of an infix operator in a frontend generator.
/// Returns zero on invalid widths, overflow or an unsupported operator.
/// This call requires neither a context nor an installed CIRCT toolchain.
/// # Safety
/// The operator bytes must remain readable and immutable until this call returns.
#[no_mangle]
pub unsafe extern "C" fn circtio_infix_width(
    op: *const u8,
    len: usize,
    left: u32,
    right: u32,
) -> u32 {
    let Some(name) = (unsafe { input(op, len) }).and_then(|s| std::str::from_utf8(s).ok()) else {
        return 0;
    };
    circt_core::builder::infix_width(name, left, right).unwrap_or(0)
}

/// Create a compiler context given an absolute UTF-8 directory containing
/// the worker executables. Invalid arguments return 0.
/// # Safety
/// The directory bytes must remain readable and immutable until this call returns.
#[no_mangle]
pub unsafe extern "C" fn circtio_context_create(dir: *const u8, len: usize) -> u64 {
    let Some(dir) = unsafe { input(dir, len) }.and_then(|x| std::str::from_utf8(x).ok()) else {
        return 0;
    };
    if !std::path::Path::new(dir).is_absolute() || dir.contains('\0') {
        return 0;
    }
    insert(Entry::Context(Context::new(dir)))
}

/// Compile one design. The format is CIRCTIO_MLIR (assembly or bytecode),
/// CIRCTIO_FIRRTL or CIRCTIO_BUILDER (a complete construction batch).
/// Pass an empty top to select the declared or unambiguous root. Flags may
/// include CIRCTIO_ALLOW_LATCHES for explicitly checked FIRRTL feedback.
/// A nonzero handle is an immutable design on success or diagnostics on
/// failure. Check circtio_result_status and release either kind exactly once.
/// # Safety
/// All input ranges must remain readable and immutable until this call returns.
#[no_mangle]
pub unsafe extern "C" fn circtio_compile(
    ctx: u64,
    format: u32,
    data: *const u8,
    len: usize,
    top: *const u8,
    top_len: usize,
    flags: u32,
) -> u64 {
    let Some(context) = get(ctx) else { return 0 };
    let Entry::Context(context) = &*context else {
        return 0;
    };
    let Some(top) = unsafe { input(top, top_len) }.and_then(|x| std::str::from_utf8(x).ok()) else {
        return 0;
    };
    let Some(data) = (unsafe { input(data, len) }) else {
        return 0;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        if flags & !CIRCTIO_ALLOW_LATCHES != 0 {
            return Err("Unknown compiler flags".to_owned());
        }
        let source = match format {
            CIRCTIO_MLIR => Input::Mlir(data),
            CIRCTIO_FIRRTL => Input::Firrtl(std::str::from_utf8(data).map_err(|e| e.to_string())?),
            CIRCTIO_BUILDER => {
                let invalid = |e| format!("Invalid hardware construction: {e}");
                let graph: serde_json::Value = serde_json::from_slice(data).map_err(invalid)?;
                if graph.get("format").is_some() {
                    Input::Typed(serde_json::from_value(graph).map_err(invalid)?)
                } else {
                    Input::Builder(serde_json::from_value(graph).map_err(invalid)?)
                }
            }
            _ => return Err("Unknown compiler input format".to_owned()),
        };
        context.compile(
            source,
            (!top.is_empty()).then_some(top),
            flags & CIRCTIO_ALLOW_LATCHES != 0,
        )
    }));
    match result {
        Ok(Ok(design)) => insert(Entry::Design(Box::new(design))),
        Ok(Err(message)) => error("compile", &message),
        Err(_) => error("compile", "Internal compiler panic"),
    }
}

/// Open a saved native simulator. This does not require a compiler context.
/// For interpreter, jit, or compiler pass the corresponding runtime library.
/// For verilator and arcilator pass an empty library. Submit a "run" request
/// with a JSON array of events. The result is an array of decimal readings.
/// # Safety
/// All strings must be readable, immutable UTF-8 for the duration of this call. Supply
/// only trusted, immutable model directories and simulator libraries with the
/// matching ABI. Opening a shared library executes native code.
#[no_mangle]
pub unsafe extern "C" fn circtio_session_open(
    dir: *const u8,
    dir_len: usize,
    target: *const u8,
    target_len: usize,
    backend: *const u8,
    backend_len: usize,
    library: *const u8,
    library_len: usize,
) -> u64 {
    let text = |ptr, len| unsafe { input(ptr, len) }.and_then(|x| std::str::from_utf8(x).ok());
    let Some(dir) = text(dir, dir_len) else {
        return 0;
    };
    let Some(target) = text(target, target_len) else {
        return 0;
    };
    let Some(backend) = text(backend, backend_len) else {
        return 0;
    };
    let Some(lib) = text(library, library_len) else {
        return 0;
    };
    let library = (!lib.is_empty()).then(|| std::path::PathBuf::from(lib));
    // SAFETY: the caller is responsible for the model and library trust boundary.
    match catch_unwind(AssertUnwindSafe(|| unsafe {
        Session::open(std::path::Path::new(dir), target, backend, library)
    })) {
        Ok(Ok(sim)) => insert(Entry::Session(sim)),
        Ok(Err(message)) => error("open", &message),
        Err(_) => error("open", "Simulator startup failed"),
    }
}

/// Submit a context, design or simulator request. Returns a result handle even for a compiler error.
/// 0 means an invalid argument or stale context. Release every nonzero handle.
/// # Safety
/// All input ranges must remain readable and immutable until this call returns.
#[no_mangle]
pub unsafe extern "C" fn circtio_request(
    ctx: u64,
    op: *const u8,
    op_len: usize,
    data: *const u8,
    len: usize,
) -> u64 {
    let Some(context) = get(ctx) else { return 0 };
    let Some(name) = unsafe { input(op, op_len) }.and_then(|x| std::str::from_utf8(x).ok()) else {
        return 0;
    };
    let Some(data) = (unsafe { input(data, len) }) else {
        return 0;
    };
    match &*context {
        Entry::Context(ctx) => reply(name, || ctx.request(name, data)),
        Entry::Design(d) => reply(name, || circt_core::query(d, name, data)),
        Entry::Session(sim) => reply(name, || {
            if name != "run" {
                return Err(format!("Unknown simulator operation {name}"));
            }
            let events =
                serde_json::from_slice(data).map_err(|e| format!("Invalid events: {e}"))?;
            serde_json::to_vec(&sim.run(events)?).map_err(|e| e.to_string())
        }),
        _ => 0,
    }
}

/// 0 on success, positive for structured diagnostics and -1 for a bad handle.
#[no_mangle]
pub extern "C" fn circtio_result_status(handle: u64) -> i32 {
    match get(handle).as_deref() {
        Some(Entry::Reply { status, .. }) => *status,
        Some(Entry::Design(_) | Entry::Session(_)) => 0,
        _ => -1,
    }
}
#[no_mangle]
pub extern "C" fn circtio_result_size(handle: u64) -> usize {
    match get(handle).as_deref() {
        Some(Entry::Reply { bytes, .. }) => bytes.len(),
        _ => 0,
    }
}

/// Copy all bytes without a trailing NUL. Returns zero if capacity is too small.
/// # Safety
/// A non-null output must point to at least capacity writable bytes.
#[no_mangle]
pub unsafe extern "C" fn circtio_result_copy(handle: u64, out: *mut u8, capacity: usize) -> usize {
    let Some(entry) = get(handle) else { return 0 };
    let Entry::Reply { bytes, .. } = &*entry else {
        return 0;
    };
    if out.is_null() || capacity < bytes.len() {
        return 0;
    }
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
    bytes.len()
}

/// Release a live handle once. Returns 1 on success, otherwise 0.
#[no_mangle]
pub extern "C" fn circtio_release(handle: u64) -> i32 {
    let removed = registry().entries.remove(&handle);
    i32::from(removed.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_unwind_across_ffi() {
        let handle = reply("panic-test", || panic!("diagnostic test"));
        assert_eq!(circtio_result_status(handle), 1);
        assert_eq!(circtio_release(handle), 1);
    }
    #[test]
    fn malformed_arguments() {
        assert_eq!(unsafe { circtio_context_create(std::ptr::null(), 1) }, 0);
        let handle = insert(Entry::Context(Context::new("/")));
        assert_eq!(circtio_result_status(handle), -1);
        assert_eq!(
            unsafe { circtio_request(handle, std::ptr::null(), 1, std::ptr::null(), 0) },
            0
        );
        assert_eq!(circtio_release(handle), 1);
    }
}
