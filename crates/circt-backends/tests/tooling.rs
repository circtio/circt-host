//! File and in-memory compiler products use the same tool choices.
use circt_backends::{rtl, Design, Toolchain};
use serde_json::json;
use std::{env, fs};

fn tools() -> Toolchain {
    Toolchain::new(
        env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN to the worker directory"),
    )
}
const PASSTHROUGH: &str = "hw.module @Pass(in %i : i8, out o : i8) { hw.output %i : i8 }\n";

#[test]
fn export_uses_private_hierarchy_and_keeps_the_original() {
    let source = format!(
        "{PASSTHROUGH}
hw.module @Top(in %a : i8, out b : i8) {{
    %b = hw.instance \"leaf\" @Pass(i: %a: i8) -> (o: i8)
    hw.output %b : i8
}}
hw.module @Unused() {{ hw.output }}
"
    );
    let design = Design::from_mlir(&tools(), source.as_bytes(), Some("Top")).unwrap();
    let before = design.mlir().to_owned();
    let verilog = design.verilog(&[]).unwrap();
    assert_eq!(verilog, rtl::query(&design, "rtl.verilog", b"{}").unwrap());
    let verilog = String::from_utf8(verilog).unwrap();
    assert!(verilog.contains("module Top"), "{verilog}");
    assert!(!verilog.contains("Unused"));
    let arc = rtl::query(&design, "rtl.arcilator-input", &[]).unwrap();
    let text = String::from_utf8(arc).unwrap();
    assert!(text.contains("hw.module @Top"));
    assert!(
        !text.contains("Unused") && !text.contains("hw.instance"),
        "{text}"
    );
    assert_eq!(design.mlir(), before);
}

#[test]
fn file_export_reports_exact_invocation_and_checks_tool() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("a b.mlir");
    let output = dir.path().join("v");
    fs::write(&input, PASSTHROUGH).unwrap();
    let mut params = json!({"mlir_path":input,"out_path":output,"split":true});
    params["tool"] = json!("circt-opt");
    let failure = rtl::request(&tools(), "rtl.export", params.clone()).unwrap();
    assert_eq!(failure["success"], false);
    assert!(failure["stderr"]
        .as_str()
        .unwrap()
        .contains("requires firtool"));
    assert!(!output.exists());
    params["tool"] = json!("firtool");
    let result = rtl::request(&tools(), "rtl.export", params).unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(result["command"]
        .as_str()
        .unwrap()
        .contains("a\\ b.mlir --split-verilog"));
    assert!(fs::read_to_string(output.join("Pass.sv"))
        .unwrap()
        .contains("module Pass"));
}

#[test]
fn flags_can_be_replaced_without_duplicates() {
    let args = rtl::request(
        &tools(),
        "rtl.export-command",
        json!({
            "mlir_path":"a.mlir","out_path":"a.v","input_format":"fir",
            "extra_args":["--format=mlir","--lowering-options=omitVersionComment"]
        }),
    )
    .unwrap();
    assert_eq!(
        args,
        json!([
            "firtool",
            "a.mlir",
            "--verilog",
            "-o",
            "a.v",
            "--format=mlir",
            "--lowering-options=omitVersionComment"
        ])
    );
    let args = rtl::request(&tools(), "rtl.arcilator-command", json!({
        "mlir_path":"a.mlir","out_path":"a.ll","state_file":"layout.json","extra_args":["--split-funcs-threshold=202"]
    })).unwrap();
    assert_eq!(
        args,
        json!([
            "arcilator",
            "a.mlir",
            "--no-generate-driver",
            "--split-funcs-threshold=202",
            "--state-file=layout.json",
            "-o",
            "a.ll"
        ])
    );
    let explicit = rtl::request(
        &tools(),
        "rtl.arcilator-command",
        json!({
            "mlir_path":"a.mlir","out_path":"a.ll","state_file":"layout.json",
            "extra_args":["--no-generate-driver","--split-funcs-threshold=202"]
        }),
    )
    .unwrap();
    assert_eq!(args, explicit);
}

#[test]
fn arc_preparation_records_stages_and_applies_typed_stubs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("a.mlir");
    let work = dir.path().join("work");
    fs::write(&input, PASSTHROUGH).unwrap();
    let mut params = json!({"mlir_path":input,"work_dir":work,"base_name":"leaf",
        "strict":true,"top":"Pass","stub_modules":[{"name":"Pass","outputs":{"o":{"const":29}}}]});
    let result = rtl::request(&tools(), "rtl.prepare-arc", params.clone()).unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["transformed_modules"], json!(["Pass"]));
    assert_eq!(result["normalize"]["passes"], json!(["stub-modules"]));
    assert_eq!(
        result["arc_mlir_path"],
        json!(work.join("07.leaf.arc.mlir"))
    );
    assert!(fs::read_to_string(work.join("04.leaf.hwseq.mlir"))
        .unwrap()
        .contains("hw.constant 29 : i8"));
    assert_eq!(fs::read_to_string(&input).unwrap(), PASSTHROUGH);
    params["stub_modules"] = json!([]);
    params["include"] = json!(["to_arc"]);
    let result = rtl::request(&tools(), "rtl.prepare-arc", params).unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["normalize"]["skipped"], true);
    assert_eq!(result["hwseq_mlir_path"], serde_json::Value::Null);
    assert!(result["arc"]["command"]
        .as_str()
        .unwrap()
        .contains("01.leaf.input.core.mlir --convert-to-arcs"));
}

#[test]
fn arcilator_prefers_hwseq_and_honors_debug_locations_in_names() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("a.mlir");
    let work = dir.path().join("work");
    let source = PASSTHROUGH.replace(" }", " } loc(\"source.llhd.mlir\":2:1)");
    fs::write(&input, source).unwrap();
    let params =
        json!({"mlir_path":input,"work_dir":work,"base_name":"quick","stage_index_offset":1});
    let result = rtl::request(&tools(), "rtl.prepare-arcilator", params).unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["arc"]["skipped"], true);
    assert_eq!(result["arc_mlir_path"], serde_json::Value::Null);
    assert_eq!(
        result["arcilator_input_mlir_path"],
        json!(work.join("07.quick.flattened.cleaned.hwseq.mlir"))
    );
}

#[test]
fn failures_stop_before_writing_later_stages() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("a.mlir");
    let work = dir.path().join("work");
    fs::write(&input, PASSTHROUGH).unwrap();
    let mut params = json!({"mlir_path":input,"work_dir":work,"cleanup_mode":"syntax_only","stub_modules":["Pass"]});
    let failure = rtl::request(&tools(), "rtl.prepare-arc", params.clone()).unwrap();
    assert_eq!(failure["success"], false);
    assert!(failure["normalize"]["stderr"]
        .as_str()
        .unwrap()
        .contains("stub_modules"));
    assert!(!work.join("04.import.hwseq.mlir").exists());
    params["base_name"] = json!("../escape");
    assert!(rtl::request(&tools(), "rtl.prepare-arc", params.clone()).is_err());
    params["base_name"] = json!("leaf");
    params["include"] = json!(["unrecognized"]);
    assert!(rtl::request(&tools(), "rtl.prepare-arc", params).is_err());
}

#[test]
fn file_helpers_share_the_staging_rules_and_verify_origin() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("07.Pass.arc.mlir");
    let final_path = dir.path().join("08.Pass.final.arc.mlir");
    fs::write(&input, format!("{PASSTHROUGH}  dbg.variable %i\n")).unwrap();
    let request = json!({"arc_mlir_path":input});
    assert_eq!(
        rtl::request(&tools(), "rtl.finalize", request).unwrap(),
        json!(final_path)
    );
    assert_eq!(fs::read_to_string(&final_path).unwrap(), PASSTHROUGH);
    let cleanup = dir.path().join("06.Pass.flattened.cleaned.hwseq.mlir");
    let args = json!({"kind":"canonicalize","input_path":final_path,
        "output_path":cleanup,"base_name":"Pass","work_dir":dir.path()});
    let command = rtl::request(&tools(), "rtl.arc-command", args.clone()).unwrap();
    assert_eq!(
        command,
        json!([
            "circt-opt",
            final_path,
            "--canonicalize",
            "--cse",
            "-o",
            cleanup
        ])
    );
    let result = rtl::request(&tools(), "rtl.arc-step", args).unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(fs::read_to_string(cleanup)
        .unwrap()
        .contains("hw.module @Pass"));
    let llhd = dir.path().join("leftover.mlir");
    fs::write(
        &llhd,
        "hw.module @T(in %a:i1) { %s = llhd.sig %a : <i1>\n hw.output }",
    )
    .unwrap();
    let checked = json!({"arc_mlir_path":input,"check_paths":[llhd]});
    assert!(rtl::request(&tools(), "rtl.finalize", checked)
        .unwrap_err()
        .contains("left LLHD operations"));
}

#[test]
#[cfg(unix)]
fn existing_linked_outputs_cannot_replace_original_sources() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mlir");
    fs::write(&input, PASSTHROUGH).unwrap();
    std::os::unix::fs::symlink(&input, dir.path().join("04.import.hwseq.mlir")).unwrap();
    let params = json!({"mlir_path":input,"work_dir":dir.path()});
    assert!(rtl::request(&tools(), "rtl.prepare-arc", params).is_err());
    assert_eq!(fs::read_to_string(&input).unwrap(), PASSTHROUGH);
    let bad = json!({"kind":"flatten","input_path":input,"work_dir":dir.path(),"base_name":"Pass",
        "output_path":dir.path().join("../sibling/05.Pass.flattened.hwseq.mlir")});
    assert!(rtl::request(&tools(), "rtl.arc-command", bad)
        .unwrap_err()
        .contains("inside"));
}
