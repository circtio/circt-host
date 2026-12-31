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
