use circt_mlir::Context;

#[test]
fn formal_harnesses_receive_the_same_parameters_as_hardware_instances() {
    let context = Context::new().unwrap();
    // firtool emits formal harnesses alongside the hardware, with the
    // specialized parameter value carried only on the module definition.
    let source = br#"hw.module @Unit(in %i: i4, out o: i4)
      attributes {sv.attributes = [#sv.attribute<"circt_rb_param_v1_4_7_WIDTH">]} {
        hw.output %i : i4
    }
    hw.module @Parent(in %i: i4, out o: i4) {
        %y = hw.instance "child" @Unit(i: %i: i4) -> (o: i4)
        hw.output %y : i4
    }
    verif.formal @Check {bound = 4 : ui32} {
        %i = verif.symbolic_value : i4
        %y = hw.instance "dut" @Unit(i: %i: i4) -> (o: i4)
    }"#;

    let bytes = context
        .parse(source.to_vec())
        .unwrap()
        .firrtl_attributes_bytecode()
        .unwrap();
    let restored = context.parse(bytes).unwrap();
    let text = String::from_utf8(restored.assembly()).unwrap();
    for name in ["child", "dut"] {
        let expected = format!(r#"hw.instance "{name}" @Unit<WIDTH: i4 = 7>"#);
        assert!(text.contains(&expected), "{text}");
    }
}

#[test]
fn linking_preserves_typed_parameter_defaults_of_the_fixed_implementation() {
    let context = Context::new().unwrap();
    let source = br#"hw.module @Inner<WIDTH: i32 = 8, MASK: i16 = 2>(in %x: i8, out y: i8) {
        hw.output %x : i8
    }"#;
    let wrapper = br#"hw.module.extern @Inner(in %x: i8, out y: i8)
    hw.module @Outer(in %x: i8, out y: i8) {
        %value = hw.instance "child" @Inner(x: %x: i8) -> (y: i8)
        hw.output %value : i8
    }"#;

    let linked = context
        .parse(source.to_vec())
        .unwrap()
        .link_wrapper(wrapper.to_vec())
        .unwrap();
    let text = String::from_utf8(linked).unwrap();
    assert!(text.contains(r#"hw.instance "child" @Inner<WIDTH: i32 = 8, MASK: i16 = 2>"#));
    assert!(!text.contains("hw.module.extern"));
}
