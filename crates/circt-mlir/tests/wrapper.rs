use circt_mlir::Context;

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
