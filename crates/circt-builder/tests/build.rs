use circt_builder::{build, Circuit, Direction, Expr, Module};
use serde_json::{json, Value};

fn example() -> Value {
    json!({
        "top":"Pass",
        "modules":[{
            "name":"Pass",
            "ports":[{"name":"a","direction":"in","width":8},
                     {"name":"q","direction":"out","width":8}],
            "exprs":[{"signal":[8,"a"]},{"literal":[8,"1"]},{"binary":[8,"+",0,1]}],
            "assigns":[{"target":"q","expr":2,"origin":["pass.rb",12]}]
        }]
    })
}

#[test]
fn typed_and_batched_apis_emit_the_same_canonical_firrtl() {
    let mut module = Module::new("Pass");
    module.port("a", Direction::In, 8);
    module.port("q", Direction::Out, 8);
    let a = module.expr(Expr::Signal(8, "a".into()));
    let one = module.expr(Expr::Literal(8, "1".into()));
    let y = module.expr(Expr::Binary(8, "+".into(), a, one));
    module.connect("q", y).origin = Some(("pass.rb".into(), 12));
    let typed = Circuit::new("Pass", vec![module]).emit().unwrap();
    let batched = build(example()).unwrap();
    assert_eq!(batched["construction"], circt_builder::typed::FORMAT);
    assert_eq!(typed.firrtl, batched["firrtl"]);
    assert_eq!(batched["files"], json!(["pass.rb"]));
    assert_eq!(
        typed.firrtl,
        concat!(
            "FIRRTL version 7.0.0\ncircuit Pass:\n",
            "  public module Pass:\n    input a: UInt<8>\n    output q: UInt<8> @[pass.rb 12:1]\n",
            "    connect q, bits(add(a, UInt<8>(1)), 7, 0) @[pass.rb 12:1]\n"
        )
    );
    let direct = build(json!({
        "format":"circt.construction.v2", "top":"Pass",
        "modules":[{"name":"Pass","items":[
            {"op":"input","name":"a","type":{"kind":"uint","width":8}},
            {"op":"output","name":"q","type":{"kind":"uint","width":8},"loc":["pass.rb",12]},
            {"op":"literal","value":"1","type":{"kind":"uint","width":8}},
            {"op":"prim","name":"add","args":[0,2]},
            {"op":"prim","name":"bits","args":[3],"params":[7,0]}
        ],"body":[{"op":"connect","dst":1,"src":4,"loc":["pass.rb",12]}]}]
    }))
    .unwrap();
    assert_eq!(direct, batched);
}

#[test]
fn rejects_invalid_value_ids_and_cycles() {
    let mut input = example();
    input["modules"][0]["exprs"][2]["binary"][3] = json!(55);
    assert!(build(input.clone()).unwrap_err().contains("expression"));
    input["modules"][0]["exprs"][2]["binary"][3] = json!(2);
    assert!(build(input).unwrap_err().contains("expression"));
}

#[test]
fn signed_arguments_and_presets_remain_exact() {
    let input = json!({
        "top":"Top",
        "modules":[{
            "name":"Top",
            "parameters":[["OFFSET","-7"]],
            "ports":[{"name":"clk","direction":"in","width":1},
                     {"name":"reset","direction":"in","width":1},
                     {"name":"q","direction":"out","width":129}],
            "regs":[{"name":"q","width":129,"preset":"-1"}],
            "exprs":[{"literal":[129,"-1"]}],
            "processes":[{"clock":"clk","reset":"reset","reset_kind":"async",
                "reset_active_low":true,"reset_values":{"q":"0"},
                "statements":[{"assign":{"target":"q","expr":0}}]}]
        }]
    });
    let output = build(input).unwrap();
    let firrtl = output["firrtl"].as_str().unwrap();
    assert!(firrtl.contains("circt_rb_param_v1_s4_9_OFFSET"));
    assert!(firrtl.contains("circt_rb_preset_v1_129_1ffffffffffffffffffffffffffffffff"));
    assert!(firrtl.contains("asAsyncReset(not(reset))"));
    assert!(firrtl.contains("UInt<129>(680564733841876926926749214863536422911)"));
}

#[test]
fn infix_sizing_and_signedness_are_shared_by_all_clients() {
    let mut module = Module::new("Arithmetic");
    module.port("d", Direction::In, 4);
    module.port("k", Direction::In, 9);
    module.port("quotient", Direction::Out, 4);
    module.port("less", Direction::Out, 1);
    let a = module.expr(Expr::Signal(4, "d".into()));
    let b = module.expr(Expr::Signal(9, "k".into()));
    let quotient = module.infix("/", a, b).unwrap();
    let less = module.infix("slt", a, b).unwrap();
    assert_eq!(module.exprs[quotient].width(), 4);
    assert_eq!(module.exprs[less].width(), 1);
    module.connect("quotient", quotient);
    module.connect("less", less);
    let source = Circuit::new("Arithmetic", vec![module])
        .emit()
        .unwrap()
        .firrtl;
    assert!(source.contains("bits(mux(orr(k), div(pad(d, 9), k), UInt<9>(0)), 3, 0)"));
    assert!(source.contains("lt(asSInt(d), asSInt(bits(k, 3, 0)))"));
}

#[test]
fn rejects_inferred_width_drift_even_for_an_unconnected_result() {
    let mut request = example();
    // An inferred addition preserves the carry, an explicitly sized binary
    // operation can still request an intentional truncation.
    request["modules"][0]["exprs"][2] = json!({"infix":[8,"+",0,1]});
    assert!(build(request.clone())
        .unwrap_err()
        .contains("expected width 9"));
    request["modules"][0]["exprs"][2] = json!({"infix":[9,"+",0,1]});
    assert!(build(request.clone()).is_ok());
    request["modules"][0]["exprs"]
        .as_array_mut()
        .unwrap()
        .push(json!({"binary":[8,"bad_op",0,1]}));
    assert!(build(request).unwrap_err().contains("bad_op"));
}

#[test]
fn checks_hierarchy_and_instance_names_even_for_manually_batched_modules() {
    let repeated = json!({
        "top":"A", "modules":[
            {"name":"A","instances":[{"name":"u","module_name":"B"},{"name":"u","module_name":"B"}]},
            {"name":"B"}
        ]
    });
    assert!(build(repeated)
        .unwrap_err()
        .contains("Duplicate instance A.u"));
    let recursive = json!({
        "top":"A", "modules":[
            {"name":"A","instances":[{"name":"u","module_name":"B"}]},
            {"name":"B","instances":[{"name":"v","module_name":"A"}]}
        ]
    });
    assert!(build(recursive).unwrap_err().contains("Recursive"));
}

#[test]
fn rejects_invalid_widths_and_reference_to_an_internal_resize() {
    let mut input = example();
    input["modules"][0]["ports"][1]["width"] = json!(1u32 << 24);
    assert!(build(input).unwrap_err().contains("width"));
    let invalid = json!({
        "top":"Bad", "modules":[{
            "name":"Bad",
            "ports":[{"name":"clk","direction":"in","width":1},{"name":"q","direction":"out","width":6}],
            "exprs":[{"literal":[2,"1"]},{"literal":[5,"1"]},{"infix":[6,"+",0,1]}],
            "processes":[{"statements":[{"assign":{"target":"q","expr":3}}]}]
        }]
    });
    assert!(build(invalid).unwrap_err().contains("Unknown expression 3"));
}

#[test]
fn preserves_batch_order_and_validates_an_external_interface() {
    let mut request = example();
    request["top"] = json!("Top");
    request["fragment"] = json!(true);
    let first = build(request).unwrap();
    assert_eq!(first["construction"], circt_builder::typed::FORMAT);
    let mut parent = json!({
        "top":"Top", "fragment":true,
        "dependencies":first["interfaces"],
        "modules":[{"name":"Top", "instances":[{"name":"u","module_name":"Pass"}]}]
    });
    let second = build(parent.clone()).unwrap();
    assert!(second["body"]
        .as_str()
        .unwrap()
        .contains("connect u.a, UInt<8>(0)"));
    assert_eq!(second["interfaces"][0]["name"], "Top");
    assert_eq!(second["interfaces"].as_array().unwrap().len(), 1);
    let header =
        build(json!({"top":"Top","header":{"names":["Pass","Top"],"annotations":[]}})).unwrap();
    assert_eq!(header["construction"], circt_builder::typed::FORMAT);
    assert_eq!(header["header"], "FIRRTL version 7.0.0\ncircuit Top:\n");
    parent["dependencies"][0]["ports"]["a"]["name"] = json!("corrupt");
    assert!(build(parent).unwrap_err().contains("interface"));
}

#[test]
fn gate_projection_nodes_cannot_leak_into_firrtl() {
    let mut module = Module::new("Projected");
    let arg = module.expr(Expr::Literal(1, "1".into()));
    let gate = module.expr(Expr::AndInverter(1, vec![arg], vec![1]));
    assert_eq!(module.exprs[gate].width(), 1);
    assert!(Circuit::new("Projected", vec![module])
        .emit()
        .unwrap_err()
        .contains("and-inverter"));
}

#[test]
fn binds_fixed_external_integer_and_clock_ports_from_the_verified_interface() {
    use circt_builder::{emit_wrapper, Binding, ExternalPort, ExternalType, Instance};

    let mut wrapper = Module::new("Wrap");
    wrapper.port("clk", Direction::In, 1);
    wrapper.port("echo", Direction::Out, 1);
    wrapper.instances.push(Instance {
        name: "target".into(),
        module_name: "Block".into(),
        parameters: vec![],
        connections: [
            ("clk".into(), Binding::Signal("clk".into())),
            ("outclk".into(), Binding::Signal("echo".into())),
        ]
        .into_iter()
        .collect(),
    });
    let block = vec![
        ExternalPort {
            name: "clk".into(),
            direction: Direction::In,
            ty: ExternalType::Clock,
        },
        ExternalPort {
            name: "data".into(),
            direction: Direction::In,
            ty: ExternalType::UInt(7),
        },
        ExternalPort {
            name: "outclk".into(),
            direction: Direction::Out,
            ty: ExternalType::Clock,
        },
    ];
    let source = emit_wrapper(wrapper, vec![("Block".into(), block)])
        .unwrap()
        .firrtl;
    assert!(source.contains(
        "extmodule Block:\n    input clk: Clock\n    input data: UInt<7>\n    output outclk: Clock"
    ));
    assert!(source.contains("connect target.clk, asClock(clk)"));
    assert!(source.contains("connect target.data, UInt<7>(0)"));
    assert!(source.contains("connect echo, asUInt(target.outclk)"));
}

#[test]
fn shared_expression_validation_checks_all_roots_even_when_not_emitting() {
    let mut module = Module::new("Scope");
    module.expr(Expr::Case(4, 0, vec![], None));
    assert!(module
        .validate_expressions()
        .unwrap_err()
        .contains("operand 0"));
    module.exprs[0] = Expr::Literal(0, "0".into());
    assert!(module
        .validate_expressions()
        .unwrap_err()
        .contains("width 0"));
    module.exprs[0] = Expr::Literal(4, "0".into());
    module.connect("q", 1);
    assert!(module.validate_expressions().is_err());
    module.expr(Expr::Resize(8, 0));
    module.validate_expressions().unwrap();
}

#[test]
fn concatenate_many_operands_with_a_balanced_tree() {
    let mut module = Module::new("Join");
    let mut parts = Vec::new();
    for pin in ["a", "b", "c", "d", "e"] {
        module.port(pin, Direction::In, 3);
        parts.push(module.expr(Expr::Signal(3, pin.into())));
    }
    module.port("q", Direction::Out, 15);
    let join = module.expr(Expr::Concat(15, parts));
    module.connect("q", join);
    let text = Circuit::new("Join", vec![module]).emit().unwrap().firrtl;
    assert!(text.starts_with("FIRRTL version 7.0.0"));
    assert!(text.contains("cat(cat(a, b), cat(c, cat(d, e)))"), "{text}");
}
