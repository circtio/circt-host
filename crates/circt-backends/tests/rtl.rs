//! Exercise generated models through their public C port ABI. No frontend or
//! simulator package is involved in compilation, loading, or the reference trace.
use circt_backends::{rtl, Design, Toolchain};
use serde_json::json;
use std::env;
use std::ffi::{c_char, c_void};
use std::path::Path;

fn host() -> Toolchain {
    Toolchain::new(
        env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN to the worker directory"),
    )
}

const REGISTER: &[u8] = br#"
hw.module @LatchFree(in %clk: i1, in %rst: i1, in %d__in: i8, out q: i8) {
  %clock = seq.to_clock %clk
  %clear = hw.constant 42 : i8
  %q = seq.firreg %d__in clock %clock reset async %rst, %clear preset 17 : i8
  hw.output %q : i8
}
"#;

#[test]
fn checked_arc_initializer() {
    let init = |symbol| rtl::request(&host(), "rtl.initializer", json!({"symbol":symbol}));
    assert!(init(json!("bank_initial"))
        .unwrap()
        .as_str()
        .unwrap()
        .contains("bank_initial(state);"));
    assert!(init(json!(null))
        .unwrap()
        .as_str()
        .unwrap()
        .contains("(void)state;"));
    for invalid in [json!("bad();"), json!("1st"), json!(42), json!("a\n")] {
        assert!(init(invalid)
            .unwrap_err()
            .contains("Invalid Arcilator initializer"));
    }
}

#[test]
fn reject_nonportable_ports_before_invoking_a_compiler() {
    for (name, width) in [("ok", (1 << 20) + 1), ("$bad", 1)] {
        let source = format!("hw.module @Unsafe(in %{name}: i{width}, out y: i{width}) {{ hw.output %{name} : i{width} }}");
        let design = Design::from_mlir(&host(), source.as_bytes(), None).unwrap();
        for backend in ["verilator", "arcilator"] {
            let err = rtl::tools(&design, backend).unwrap_err();
            assert!(err.starts_with("Unsupported RTL:"), "{err}");
        }
    }
}

#[test]
fn mixed_async_domain_is_rejected() {
    let mixed = std::str::from_utf8(REGISTER).unwrap().replace(
        "hw.output %q",
        "%sync = seq.firreg %q clock %clock : i8\n  hw.output %sync",
    );
    let design = Design::from_mlir(&host(), mixed.as_bytes(), None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let err = rtl::build(&design, "arcilator", dir.path(), &dir.path().join("bad.so")).unwrap_err();
    assert!(
        err.contains("single isolated asynchronous reset domain"),
        "{err}"
    );
}

#[test]
fn compile_and_drive_arcilator() {
    let design = Design::from_mlir(&host(), REGISTER, None).unwrap();
    compile_and_drive(&design, "arcilator");
}

#[test]
fn flatten_arcilator_children_on_a_private_copy() {
    let parent = br#"
hw.module @Parent(in %clk: i1, in %rst: i1, in %d__in: i8, out q: i8) {
  %q = hw.instance "leaf" @LatchFree(clk: %clk: i1, rst: %rst: i1, d__in: %d__in: i8) -> (q: i8)
  hw.output %q : i8
}
"#;
    let design = Design::from_mlir(&host(), &[REGISTER, parent].concat(), None).unwrap();
    let original = design.bytecode().to_vec();
    compile_and_drive(&design, "arcilator");
    assert_eq!(design.bytecode(), original);
    assert_eq!(design.hierarchy(), ["LatchFree", "Parent"]);
}

#[test]
fn compile_and_drive_verilator() {
    let design = Design::from_mlir(&host(), REGISTER, None).unwrap();
    compile_and_drive(&design, "verilator");
}

fn compile_and_drive(design: &Design, backend: &str) {
    let identity = rtl::tools(design, backend).unwrap();
    assert!(identity.contains_key(backend));
    assert_eq!(identity["bridge"].as_str().unwrap().len(), 64);
    if backend == "arcilator" {
        let (compiler, unused) = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            ("clang", "llc")
        } else {
            ("llc", "clang")
        };
        assert!(identity[compiler].as_str().unwrap().contains("version"));
        assert!(!identity.contains_key(unused));
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("compiled.so");
    rtl::build(design, backend, dir.path(), &out).unwrap();
    test_trace(&out, backend);
}

fn test_trace(path: &Path, backend: &str) {
    type Handle = *mut c_void;
    type Create = unsafe extern "C" fn(*const c_void, usize, u32, *mut *mut c_char) -> Handle;
    type Destroy = unsafe extern "C" fn(Handle);
    type Signal = unsafe extern "C" fn(Handle, u32, *const c_char, u32, u64, *mut u64) -> i32;
    type Exec = unsafe extern "C" fn(Handle, u32, u64, u64, *mut u64, *mut *mut c_char) -> i32;
    // SAFETY: This is a freshly compiled fixture with the port_abi.h exports.
    // Keep the library alive until the last model has been destroyed.
    unsafe {
        let lib = libloading::Library::new(path).unwrap();
        let create = lib.get::<Create>(b"sim_create").unwrap();
        let destroy = lib.get::<Destroy>(b"sim_destroy").unwrap();
        let signal = lib.get::<Signal>(b"sim_signal").unwrap();
        let exec = lib.get::<Exec>(b"sim_exec").unwrap();
        let null = std::ptr::null_mut();
        let model = create(std::ptr::null(), 0, 0, null);
        assert!(!model.is_null());
        let write = |idx, value| signal(model, 5, std::ptr::null(), idx, value, &mut 0);
        let read = || {
            let mut value = 0;
            assert_eq!(signal(model, 2, c"q".as_ptr(), 0, 0, &mut value), 1);
            value
        };
        assert_eq!(write(3, 0), 0); // Cannot drive an output.
                                    // Physical clock, asynchronous reset, data and expected output.
        for (clock, reset, data, q) in [
            (0, 0, 3, 17),
            (1, 0, 0x1a5, 0xa5),
            (1, 0, 3, 0xa5),
            (1, 1, 3, 42),
            (1, 0, 3, 42),
            (0, 0, 3, 42),
            (1, 0, 3, 3),
        ] {
            assert_eq!(write(0, clock), 1);
            assert_eq!(write(1, reset), 1);
            assert_eq!(write(2, data), 1);
            assert_eq!(exec(model, 0, 0, 0, &mut 0, null), 1);
            assert_eq!(read(), q, "{backend} ({clock}, {reset}, {data})");
        }
        assert_eq!(exec(model, 5, 0, 0, &mut 0, null), 1); // Fresh power-on.
        assert_eq!(exec(model, 0, 0, 0, &mut 0, null), 1);
        assert_eq!(read(), 17);
        destroy(model);
    }
}

#[test]
fn normalization_reports_passes_and_rejects_incomplete_llhd() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("input file.mlir");
    let llhd = r#"hw.module @Pass(in %d: i1, out q: i1) {
        %wire = llhd.sig %d : <i1>
        llhd.combinational { llhd.yield }
        %q = llhd.prb %wire : i1
        hw.output %q : i1
    }"#;
    std::fs::write(&file, llhd).unwrap();
    let (normalized, passes) = rtl::normalize(&host(), &file, &[]).unwrap();
    assert!(!normalized.contains("llhd."));
    assert!(normalized.contains("hw.output %d"));
    assert!(passes.iter().any(|p| p == "--llhd-deseq"));
    let result = rtl::request(&host(), "rtl.normalize", json!({"path":file})).unwrap();
    assert_eq!(result, json!([normalized, passes]));
    std::fs::write(&file, llhd.replace("llhd.prb", "llhd.invalid")).unwrap();
    assert!(rtl::normalize(&host(), &file, &[])
        .unwrap_err()
        .contains("llhd.invalid"));
}
