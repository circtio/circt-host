//! Full subprocess boundary. Supply the standalone tools as in the host smoke test.
use serde_json::{json, Value};
use std::path::Path;

fn request(op: &str, input: Value) -> Result<Value, String> {
    let worker = std::env::var("CIRCT_HOST_BIN").unwrap_or_default();
    circt_import::request(&circt_import::Toolchain::new(worker), op, input)
}

#[test]
fn reject_overrides_before_reading_fixed_firrtl() {
    let message =
        request("import.firrtl", json!({"parameters":{"WIDTH":4},"text":""})).unwrap_err();
    assert!(message.contains("fixed configuration"), "{message}");
}

#[test]
#[ignore = "requires pinned CIRCT tools and built host worker"]
fn chisel_firrtl_recovers_typed_connections_without_ruby() {
    let src = r#"FIRRTL version 5.1.0
circuit Flip:
  public module Flip: @[src/Flip.scala 12:4]
    input clk: Clock
    input en: UInt<1>
    input d: UInt<8>
    output q: UInt<8>
    reg r: UInt<8>, clk
    when en:
      connect r, d
    connect q, r
"#;
    let report = request("import.firrtl", json!({"text":src})).unwrap();
    assert_eq!(report["top"], "Flip");
    assert_eq!(
        report["metadata"]["modules"]["Flip"]["uninitialized"],
        json!(["r"])
    );
    assert_eq!(
        report["metadata"]["modules"]["Flip"]["source"],
        "src/Flip.scala"
    );
    assert_eq!(report["modules"]["Flip"]["sequential"][0]["clock"], "clk");
    assert!(!report.to_string().contains("RHDL::Sim::"));
}

#[test]
#[ignore = "requires pinned CIRCT tools, built host worker and pyslang 10.0.0"]
fn verilog_preserves_symbolic_port_widths_and_effective_parameters() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/word.sv");
    let report = request(
        "import.verilog",
        json!({"path":file,"top":"Word","parameters":{"WIDTH":9}}),
    )
    .unwrap();
    let meta = &report["metadata"]["modules"]["Word"];
    assert_eq!(meta["configuration"], "reusable");
    assert_eq!(meta["declared_defaults"]["WIDTH"], 4);
    assert_eq!(meta["parameters"]["WIDTH"], 9);
    assert_eq!(report["modules"]["Word"]["ports"][0][2], "WIDTH");
    assert!(!report.to_string().contains("RHDL::Sim::"));
}

#[test]
fn verilog_uses_a_single_hw_output_mode() {
    use circt_import::verilog_args;
    assert_eq!(
        verilog_args(vec![]).unwrap(),
        ["--detect-memories", "--ir-hw"]
    );
    assert!(verilog_args(vec!["--ir-hw".into(), "--ir-hw".into()]).is_err());
    assert!(verilog_args(vec!["--ir-moore".into()]).is_err());
}

#[test]
#[ignore = "requires pinned CIRCT tools and built host worker"]
fn standalone_compile_and_raise_keep_the_startup_value() {
    use circt_import::{compile_verilog, read_hw, CompileRequest, Toolchain};
    let tools = Toolchain::new(std::env::var("CIRCT_HOST_BIN").unwrap());
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("State.sv");
    std::fs::write(&path,"module State(input clk,d, output reg q); initial q=1'b1; always @(posedge clk) q<=d; endmodule").unwrap();
    let output = compile_verilog(
        &tools,
        &CompileRequest {
            path,
            top: Some("State".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let design = output.design(&tools).unwrap();
    assert_eq!(design.top(), "State");
    let recovered = read_hw(&tools, design.bytecode(), None).unwrap();
    assert_eq!(recovered["modules"][0]["regs"][0]["preset"], "1");
    assert_eq!(recovered["plans"][0]["sequential"], true);
    assert_eq!(recovered["plans"][0]["missing_outputs"], json!([]));
    assert!(output.provenance["command"]
        .as_str()
        .unwrap()
        .contains("attach-presets"));
}

#[test]
#[ignore = "requires pinned CIRCT tools and built host worker"]
fn mixed_manifest_compiles_the_actual_staged_sources() {
    use circt_import::{compile_mixed, CompileRequest, Toolchain};
    let tools = Toolchain::new(std::env::var("CIRCT_HOST_BIN").unwrap());
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("manifest.yaml");
    std::fs::write(
        temp.path().join("unit.sv"),
        "module Unit(input a,output y); assign y=~a; endmodule",
    )
    .unwrap();
    std::fs::write(&path,"version: 1\ntop: { name: Unit, language: verilog, file: unit.sv }\nfiles:\n  - { path: unit.sv, language: verilog }\n").unwrap();
    let output = compile_mixed(
        &tools,
        &CompileRequest {
            path,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(output.files.len(), 1);
    assert!(output.files[0].ends_with("unit.sv"));
    assert_eq!(output.provenance["top_language"], "verilog");
    assert_eq!(output.design(&tools).unwrap().top(), "Unit");
    assert!(output.mlir.contains("comb.xor"));
}
