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
fn native_import_applies_structured_stubs_without_rewriting_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mlir");
    fs::write(&path, PASSTHROUGH).unwrap();
    let normalize = |stubs| {
        rtl::request(
            &tools(),
            "rtl.normalize",
            json!({
                "path":path,"wired_or":[],"stub_modules":stubs
            }),
        )
    };
    let plain = normalize(json!([])).unwrap();
    assert_eq!(plain, json!([PASSTHROUGH, []]));
    let stubbed = normalize(json!([{"module":"Pass","outputs":{"o":{"const":29}}}])).unwrap();
    assert_eq!(stubbed[1], json!(["stub-modules"]));
    assert!(stubbed[0].as_str().unwrap().contains("hw.constant 29 : i8"));
    let named = normalize(json!(["Pass"])).unwrap();
    assert!(named[0].as_str().unwrap().contains("hw.constant 0 : i8"));
    assert!(normalize(json!(["Unknown"])).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), PASSTHROUGH);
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

#[test]
fn a_single_array_writer_can_hold_its_own_probe() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mem.mlir");
    let source = r#"
      hw.module @Mem(in %clk : i1, in %idx : i1, in %d : i8, in %we : i1, out q : i8) {
        %z = hw.aggregate_constant [0 : i8, 0 : i8] : !hw.array<2xi8>
        %t = llhd.constant_time <0ns, 0d, 1e>
        %clock = seq.to_clock %clk
        %mem = llhd.sig %z : <!hw.array<2xi8>>
        llhd.drv %mem, %z after %t : !hw.array<2xi8>
        %probe = llhd.prb %mem : !hw.array<2xi8>
        %read = hw.array_get %probe[%idx] : !hw.array<2xi8>, i1
        %update = hw.array_inject %probe[%idx], %d : !hw.array<2xi8>, i1
        %next = comb.mux %we, %update, %probe : !hw.array<2xi8>
        %reg = seq.firreg %next clock %clock : !hw.array<2xi8>
        llhd.drv %mem, %reg after %t : !hw.array<2xi8>
        hw.output %read : i8
      }"#;
    let normalize = |source: &str| {
        fs::write(&path, source).unwrap();
        rtl::normalize(&tools(), &path, &[])
    };
    let (text, _) = normalize(source).unwrap();
    assert!(text.contains("seq.firmem.write_port"));
    assert!(text.contains("seq.firmem.read_port"));
    assert!(!text.contains("llhd."));
    let invalid = source.replace("%update, %probe", "%update, %z");
    assert!(normalize(&invalid).is_err());
}

#[test]
fn only_single_delta_aliases_can_become_zero_time_wires() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("delay.mlir");
    for (time, legal) in [
        ("0s, 1d, 0e", true),
        ("0s, 0d, 1e", true),
        ("0s, 2d, 0e", false),
        ("1ns, 0d, 0e", false),
    ] {
        let source = format!(
            "hw.module @Delay(in %a: i8, out y: i8) {{
               %value = llhd.delay %a by <{time}> : i8
               hw.output %value : i8
             }}"
        );
        fs::write(&path, source).unwrap();
        let result = rtl::normalize(&tools(), &path, &[]);
        if legal {
            let (text, _) = result.unwrap();
            assert!(text.contains("hw.output %a : i8"), "{text}");
            assert!(!text.contains("llhd."), "{text}");
        } else {
            assert!(result.is_err(), "accepted {time}");
        }
    }
}
