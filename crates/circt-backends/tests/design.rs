use circt_backends::{Design, Toolchain};
fn host() -> Toolchain {
    Toolchain::new(
        std::env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN to the worker directory"),
    )
}
const REG: &[u8] = br#"hw.module @Reg8(in %clock: !seq.clock, in %d: i8, out q: i8) {
 %r = seq.compreg %d, %clock : i8 loc("reg.sv":12:6)
 hw.output %r : i8
}"#;
#[test]
fn register_is_independent_of_ruby() {
    let tools = host();
    let d = Design::from_mlir(&tools, REG, None).unwrap();
    assert_eq!(d.top(), "Reg8");
    assert_eq!(d.interface()[0].width, 1);
    let copy = Design::from_mlir(&tools, d.bytecode(), Some("Reg8")).unwrap();
    assert_eq!(d.bytecode(), copy.bytecode());
    assert_eq!(
        d.definitions()["Reg8"].operations[0].origins[0].file,
        "reg.sv"
    );
}
#[test]
fn ambiguous_and_wrong_top() {
    let tools = host();
    let unit = [
        REG,
        b"\nhw.module @Pass(in %a: i1, out q: i1) { hw.output %a : i1 }",
    ]
    .concat();
    assert!(Design::from_mlir(&tools, &unit, None)
        .err()
        .unwrap()
        .contains("single top"));
    assert!(Design::from_mlir(&tools, &unit, Some("Missing"))
        .err()
        .unwrap()
        .contains("Unknown CIRCT top"));
    let d = Design::from_mlir(&tools, &unit, Some("Pass")).unwrap();
    assert_eq!(d.hierarchy(), ["Pass"]);
}
#[test]
fn named_storage_and_source_map() {
    let d = Design::from_mlir(&host(), REG, None).unwrap();
    let flat = d.flat("").unwrap();
    assert_eq!(flat.regs[0].name, "r");
    assert_eq!(flat.processes[0].clock.as_deref(), Some("clock"));
    assert_eq!(flat.assigns[0].target, "q");
    let map = d.source_map(&Default::default()).unwrap();
    assert_eq!(map["signals"]["q"][0], "Reg8/0");
    assert_eq!(map["operations"]["Reg8/0"]["origins"][0]["file"], "reg.sv");
    assert_eq!(d.flat("u").unwrap().regs[0].name, "u__r");
    assert_eq!(d.local_modules().unwrap()[0].regs[0].name, "r");
}
#[test]
fn abi_one_plan_is_checked_and_reusable() {
    let d = Design::from_mlir(&host(), REG, None).unwrap();
    let key = d
        .model_key("interpreter", "test", 1, &Default::default())
        .unwrap();
    let plan = d.plan(&key).unwrap();
    assert_eq!(&plan[..8], b"RHDP\x01\0\0\0");
    assert_eq!(circt_backends::check_plan(&plan).unwrap(), key);
    let mut damaged = plan;
    *damaged.last_mut().unwrap() ^= 0x40;
    assert!(circt_backends::check_plan(&damaged).is_err());
    assert!(d.plan("invalid").is_err());
}

#[test]
fn shared_producer_keeps_its_assignment_locations_after_bytecode_replay() {
    let tools = host();
    let src = br#"
        hw.module @Shared(in %a: i1, in %b: i1,
                          out p: i2 loc("circuit.rb":22:1), out q: i2 loc("circuit.rb":26:1)) {
          %x = comb.concat %a, %b : i1, i1 loc("circuit.rb":17:1)
          hw.output %x, %x : i2, i2
        }
    "#;
    let d = Design::from_mlir(&tools, src, None).unwrap();
    let loaded = Design::from_mlir(&tools, d.bytecode(), None).unwrap();
    let map = loaded.source_map(&Default::default()).unwrap();
    for output in ["p", "q"] {
        let id = map["signals"][output][0].as_str().unwrap();
        let lines = map["operations"][id]["origins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|origin| origin["line"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(lines, [17, 22, 26]);
    }
}

#[test]
fn port_locations_do_not_rename_register_storage() {
    let tools = host();
    let src = br#"
        hw.module @Cpu(in %clk: !seq.clock, in %reset: i1, in %d: i16,
                       out q: i16 loc("rhdl.q"("cpu.rb":23:1)),
                       out mirror: i16 loc("cpu.rb":33:1)) {
          %vector = hw.constant 65532 : i16
          %addr_q = seq.firreg %d clock %clk reset async %reset, %vector : i16 loc("rhdl.addr"("cpu.rb":12:3))
          hw.output %addr_q, %addr_q : i16, i16
        }
    "#;
    let d = Design::from_mlir(&tools, src, None).unwrap();
    let loaded = Design::from_mlir(&tools, d.bytecode(), None).unwrap();
    let model = loaded.flat("").unwrap();
    assert_eq!(model.regs[0].name, "addr");
    assert_eq!(model.processes[0].reset_values["addr"].to_string(), "65532");
    let map = loaded.source_map(&Default::default()).unwrap();
    let id = map["signals"]["q"][0].as_str().unwrap();
    let sites = map["operations"][id]["origins"].as_array().unwrap();
    assert_eq!(sites.len(), 3);
    assert_eq!(sites[0]["name"], "rhdl.addr");
    assert_eq!(sites[1]["name"], "rhdl.q");
    assert_eq!(sites[2]["line"], 33);
}

#[test]
fn forwarded_outputs_keep_distinct_sites_without_renaming_their_input() {
    let src = br#"
        hw.module @Passthrough(in %en: i1,
             out a: i1 loc("bridge.rb":11:1), out b: i1 loc("bridge.rb":13:1)) {
          hw.output %en, %en : i1, i1
        }
    "#;
    let d = Design::from_mlir(&host(), src, None).unwrap();
    let map = d.source_map(&Default::default()).unwrap();
    for (output, line) in [("a", 11), ("b", 13)] {
        let ids = map["signals"][output].as_array().unwrap();
        assert_eq!(ids.len(), 1);
        let op = &map["operations"][ids[0].as_str().unwrap()];
        assert_eq!(op["kind"], "hw.output");
        assert_eq!(op["origins"][0]["line"], line);
    }
    assert!(map["signals"].get("en").is_none());
}

#[test]
fn bulk_and_flipped_ports_keep_firrtl_assignment_locations_through_bytecode() {
    let tools = host();
    let source = r#"FIRRTL version 7.0.0
circuit Bulk:
  public module Bulk:
    input upstream: { data: UInt<3>, flip ready: UInt<1> }
    output downstream: { data: UInt<3>, flip ready: UInt<1> }
    input lanes: UInt<3>[2]
    output result: UInt<3>[2]
    connect result, lanes @[ports.rb 12:3]
    connect downstream, upstream @[ports.rb 13:3]
"#;
    let design = Design::from_firrtl(&tools, source, None, false).unwrap();
    let saved = Design::from_mlir(&tools, design.bytecode(), None).unwrap();
    let map = saved.source_map(&Default::default()).unwrap();
    for (pin, line) in [
        ("result_0", 12),
        ("result_1", 12),
        ("upstream_ready", 13),
        ("downstream_data", 13),
    ] {
        let id = map["signals"][pin][0].as_str().unwrap();
        let origin = &map["operations"][id]["origins"][0];
        assert_eq!(origin["file"], "ports.rb", "{pin}");
        assert_eq!(origin["line"], line, "{pin}");
    }
}

#[test]
fn an_indexed_case_can_hold_a_data_arm() {
    // FIRRTL can fold a case mux on a latch into array_create + array_get.
    // In HW array syntax the rightmost operand is at index zero.
    let source = br#"hw.module @Fuse(in %rid: i2, in %rst_n: i1, in %d: i9, out q: i9) {
      %zero = hw.constant 0 : i9
      %hold = comb.mux %rst_n, %selected, %zero : i9
      %cases = hw.array_create %hold, %hold, %d, %hold : i9
      %selected = hw.array_get %cases[%rid] : !hw.array<4xi9>, i2
      hw.output %selected : i9
    }"#;
    let design = Design::from_mlir(&host(), source, None).unwrap();
    design.validate_latches().unwrap();
    assert!(design.flat("").is_ok());
}

#[test]
fn a_legal_data_arm_cannot_hide_a_selector_or_inverted_cycle() {
    let programs = [
        r#"%cases = hw.array_create %selected, %d, %d, %d : i2
           %selected = hw.array_get %cases[%selected] : !hw.array<4xi2>, i2"#,
        r#"%inverted = comb.xor %selected, %d : i2
           %cases = hw.array_create %selected, %d, %d, %inverted : i2
           %selected = hw.array_get %cases[%rid] : !hw.array<4xi2>, i2"#,
        r#"%inverted = comb.xor %selected, %d : i2
           %selected = comb.mux %en, %selected, %inverted : i2"#,
    ];
    for body in programs {
        let source = format!(
            "hw.module @Bad(in %en: i1, in %rid: i2, in %d: i2, out q: i2) {{
          {body}
          hw.output %selected : i2
        }}"
        );
        let design = Design::from_mlir(&host(), source.as_bytes(), None).unwrap();
        let error = design.validate_latches().expect_err(body);
        assert!(error.contains("combinational cycle"), "{body}: {error}");
    }
}

#[test]
fn integer_arithmetic_on_verified_hw_inputs_preserves_local_casts() {
    let src = br#"
        hw.module @Extend(in %a: i4, in %sel: i1, out y: i12) {
          %zero = arith.constant 0 : i4
          %flipped = arith.xori %a, %zero : i4
          %chosen = arith.select %sel, %flipped, %zero : i4
          %wide = arith.extui %chosen : i4 to i8
          %word = comb.concat %a, %wide : i4, i8
          hw.output %word : i12
        }
    "#;
    let design = Design::from_mlir(&host(), src, None).unwrap();
    let module = design.flat("").unwrap();
    assert_eq!(module.assigns[0].target, "y");
    assert!(module
        .exprs
        .iter()
        .any(|expr| matches!(expr, circt_projection::Expr::Resize(8, _))));
    design.local_modules().unwrap();
}

#[test]
fn folded_one_bit_set_and_clear_require_an_independent_input() {
    let tools = host();
    for (gate, operands, width, valid) in [
        ("or", "%enable, %q", 1, true),
        ("and", "%q, %enable", 1, true),
        ("or", "%q, %q", 1, false),
        ("and", "%q, %q", 1, false),
        ("xor", "%enable, %q", 1, false),
        ("or", "%enable, %q", 2, false),
    ] {
        let source = format!(
            "hw.module @Hold(in %enable: i{width}, out out: i{width}) {{
               %q = comb.{gate} {operands} : i{width}
               hw.output %q : i{width}
             }}"
        );
        let design = Design::from_mlir(&tools, source.as_bytes(), None).unwrap();
        assert_eq!(design.validate_latches().is_ok(), valid, "{source}");
    }
}
