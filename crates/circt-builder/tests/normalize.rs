//! A v1 batch must lower to ordinary, serializable typed construction. Replay
//! that graph through the same entry point used by a native v2 frontend.
use circt_builder::typed::{self, Action, Operation, Type};
use circt_builder::{build, Circuit, Direction, Expr, Module};
use serde_json::{json, Value};

fn replay(source: Value) -> (typed::Circuit, String) {
    let input: Circuit = serde_json::from_value(source.clone()).unwrap();
    let (graph, labels) = input.into_typed().unwrap();
    assert_eq!(graph.format, typed::FORMAT);
    let request = serde_json::to_value(&graph).unwrap();
    // In the v2 contract an omitted image and a nonempty array are
    // allowed, but null is not an image.
    for module in request["modules"].as_array().unwrap() {
        for item in module["items"].as_array().unwrap() {
            for key in ["initial", "preset"] {
                if let Some(image) = item.get(key) {
                    assert!(!image.as_array().unwrap().is_empty());
                }
            }
        }
    }
    let direct = build(request).unwrap();
    let normalized = build(source).unwrap();
    assert_eq!(normalized["construction"], typed::FORMAT);
    assert_eq!(normalized["firrtl"], direct["firrtl"]);
    assert_eq!(normalized["files"], direct["files"]);
    assert_eq!(normalized["latches"], json!(labels));
    assert_eq!(direct["latches"], json!([]));
    (graph, normalized["firrtl"].as_str().unwrap().to_owned())
}

#[test]
fn typed_conversion_checks_the_selected_top_before_returning_a_graph() {
    let input = Circuit::new("Missing", vec![Module::new("Defined")]);
    assert_eq!(
        input.into_typed().unwrap_err(),
        "Unknown FIRRTL top Missing"
    );
}

#[test]
fn reversed_hierarchy_and_bounded_batches_resolve_flipped_fields_and_vectors() {
    let child = json!({
        "name":"Pair$8", "parameters":[["MASK","-2"]],
        "ports":[
            {"name":"x","direction":"in","width":8,"aggregate":"pair","member":"flip"},
            {"name":"y","direction":"out","width":8,"aggregate":"pair","member":"9"},
            {"name":"low","direction":"in","width":8,"aggregate":"data","member":0},
            {"name":"high","direction":"in","width":8,"aggregate":"data","member":1,"default":"12"}
        ],
        "exprs":[{"signal":[8,"x"]},{"signal":[8,"high"]},{"binary":[8,"^",0,1]}],
        "assigns":[{"target":"y","expr":2,"origin":["leaf.rb",13]}]
    });
    let parent = json!({
        "name":"Top", "ports":[
            {"name":"in$data","direction":"in","width":8},
            {"name":"q","direction":"out","width":8}
        ],
        "instances":[{"name":"child", "module_name":"Pair$8", "connections":{"x":"in$data","y":"q"}}]
    });
    let (graph, source) = replay(json!({"top":"Top","modules":[parent,child]}));
    assert_eq!(graph.modules[0].name, "Top");
    assert!(matches!(graph.modules[1].items[0].operation,
        Operation::Input { r#type: Type::Bundle { ref fields }, .. } if fields[1].flip));
    assert!(source.contains("input pair: { `flip`: UInt<8>, flip `9`: UInt<8> }"));
    assert!(source.contains("connect child.pair.`flip`, in$data"));
    assert!(source.contains("connect q, child.pair.`9`"));
    assert!(source.contains("connect child.data[1], UInt<8>(12)"));
    assert!(source.contains("circt_rb_param_v1_s3_6_MASK"));

    let (_, first) = replay(json!({"top":"Top","modules":[child,parent]}));
    let leaf = build(json!({"top":"Top","fragment":true,"modules":[child]})).unwrap();
    let root = build(
        json!({"top":"Top","fragment":true,"modules":[parent],"dependencies":leaf["interfaces"]}),
    )
    .unwrap();
    let header = build(
        json!({"top":"Top","header":{"names":["Pair$8","Top"],"annotations":leaf["annotations"]}}),
    )
    .unwrap();
    let joined = format!(
        "{}{}\n{}",
        header["header"].as_str().unwrap(),
        leaf["body"].as_str().unwrap(),
        root["body"].as_str().unwrap()
    );
    assert_eq!(joined, first);
    assert_eq!(leaf["files"], json!(["leaf.rb"]));
}

#[test]
fn clock_dependencies_old_state_and_self_reset_use_backward_references_only() {
    let (graph, source) = replay(json!({"top":"State","modules":[{
        "name":"State",
        "ports":[{"name":"clk","width":1,"direction":"in"},
                 {"name":"d","width":5,"direction":"in"},
                 {"name":"q","width":5,"direction":"out"}],
        "regs":[{"name":"q","width":5,"preset":"-1"},{"name":"gate","width":1}],
        "exprs":[{"signal":[5,"d"]},{"signal":[1,"gate"]},{"unary":[1,"~",1]}],
        "processes":[
            {"clock":"gate","statements":[{"assign":{"target":"q","expr":0,"origin":["state.rb",5]}}]},
            {"clock":"clk","reset":"gate","reset_kind":"sync","reset_values":{"gate":"0"},
             "statements":[{"assign":{"target":"gate","expr":2}}]}
        ]
    }]}));
    let regs = graph.modules[0]
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            if let Operation::Reg {
                name,
                clock,
                reset,
                init,
                ..
            } = &item.operation
            {
                assert!(*clock < index);
                assert!(reset.is_none_or(|id| id < index));
                assert!(init.is_none_or(|id| id < index));
                Some(name.as_str())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(regs, ["gate", "q_q"]);
    assert!(source.contains("regreset gate: UInt<1>, asClock(clk), _gate_ctrl, UInt<1>(0)"));
    assert!(source.contains("connect _gate_ctrl, gate"));
    assert!(source.contains("reg q_q: UInt<5>, asClock(gate) @[state.rb 5:1]"));
    assert!(source.contains("circt_rb_preset_v1_5_1f"));
    assert!(source.contains("connect q_q, d @[state.rb 5:1]"));
}

#[test]
fn mixed_storage_has_guarded_ports_enabled_old_data_and_compact_presets() {
    let (graph, source) = replay(json!({"top":"Storage","modules":[{
        "name":"Storage",
        "ports":[{"name":"clk","width":1,"direction":"in"},
                 {"name":"en","width":1,"direction":"in"},
                 {"name":"addr","width":7,"direction":"in"},
                 {"name":"d","width":5,"direction":"in"},
                 {"name":"q","width":5,"direction":"out"},
                 {"name":"held","width":5,"direction":"out"},
                 {"name":"word","width":5,"direction":"out"}],
        "memories":[{"name":"ram","width":5,"depth":4},
                    {"name":"image","width":5,"depth":3,"initial_data":["1","-1","3"]}],
        "exprs":[{"signal":[7,"addr"]},{"signal":[5,"d"]},{"signal":[1,"en"]},
                 {"memory_read":[5,"ram",0]},{"memory_read":[5,"image",0]}],
        "assigns":[{"target":"q","expr":3},{"target":"word","expr":4}],
        "sync_read_ports":[{"memory":"ram","clock":"clk","addr":0,"data":"held","enable":2}],
        "write_ports":[{"memory":"ram","clock":"clk","addr":0,"data":1,"enable":2},
                       {"memory":"image","clock":"clk","addr":0,"data":1,"enable":2}]
    }]}));
    let module = &graph.modules[0];
    let count = |filter: fn(&Operation) -> bool| {
        module.items.iter().filter(|i| filter(&i.operation)).count()
    };
    assert_eq!(count(|op| matches!(op, Operation::Memory { .. })), 1);
    assert_eq!(count(|op| matches!(op, Operation::Read { .. })), 2);
    assert_eq!(count(|op| matches!(op, Operation::Write { .. })), 1);
    assert_eq!(
        count(|op| matches!(
            op,
            Operation::Reg {
                r#type: Type::Vec { .. },
                ..
            }
        )),
        1
    );
    assert!(module
        .body
        .iter()
        .any(|stmt| matches!(stmt.action, Action::When { .. })));
    assert!(source.contains("read-latency => 0"));
    assert!(source.contains("read-under-write => old"));
    assert!(source.contains("connect held_q, mux(en,"));
    assert!(source.contains("lt(addr, UInt<7>(4))"));
    assert!(source.contains("lt(addr, UInt<7>(3))"));
    assert!(source.contains("circt_rb_preset_v1_15_fe1"));
}

#[test]
fn recognized_latch_labels_stay_outside_the_typed_graph() {
    let input = json!({"top":"Latch","modules":[{
        "name":"Latch","ports":[{"name":"gate","direction":"in","width":1},
            {"name":"d","direction":"in","width":1},{"name":"q","direction":"out","width":1}],
        "exprs":[{"signal":[1,"gate"]},{"signal":[1,"d"]},{"signal":[1,"q"]},{"mux":[1,0,1,2]}],
        "assigns":[{"target":"q","expr":3}]
    }]});
    assert_eq!(build(input.clone()).unwrap()["latches"], json!(["Latch.q"]));
    let (_, source) = replay(input);
    assert!(source.contains("connect q, mux(gate, d, q)"));
}

#[test]
fn a_case_without_keys_never_reads_its_selector() {
    let mut module = Module::new("EmptyCase");
    module.port("addr", Direction::In, 2);
    module.port("q", Direction::Out, 4);
    module.memories.push(circt_builder::Memory {
        name: "bank".into(),
        width: 4,
        depth: 4,
        initial_data: vec!["3".into(), "4".into(), "5".into(), "6".into()],
    });
    let addr = module.expr(Expr::Signal(2, "addr".into()));
    let read = module.expr(Expr::MemoryRead(4, "bank".into(), addr));
    let default = module.expr(Expr::Literal(4, "11".into()));
    let from_read = module.expr(Expr::Case(4, read, vec![], Some(default)));
    let mut result = read;
    for _ in 0..16_000 {
        result = module.expr(Expr::Case(4, result, vec![(vec![], read)], Some(from_read)));
    }
    module.connect("q", result);
    let (graph, _) = Circuit::new("EmptyCase", vec![module])
        .into_typed()
        .unwrap();
    assert_eq!(graph.modules[0].items.len(), 3);
    let text = graph.emit().unwrap().firrtl;
    assert!(!text.contains("bank"));
    assert!(text.contains("connect q, UInt<4>(11)"));
}

#[test]
fn shared_and_deep_expressions_are_bounded_without_using_the_call_stack() {
    let mut module = Module::new("Deep");
    module.port("d", Direction::In, 8);
    module.port("q", Direction::Out, 8);
    let mut value = module.expr(Expr::Signal(8, "d".into()));
    for _ in 0..16_000 {
        value = module.expr(Expr::Unary(8, "~".into(), value));
    }
    for _ in 0..64 {
        value = module.expr(Expr::Binary(8, "+".into(), value, value));
    }
    module.connect("q", value);
    let text = Circuit::new("Deep", vec![module]).emit().unwrap().firrtl;
    assert_eq!(text.matches("add(").count(), 64);
    assert_eq!(text.matches("not(").count(), 16_000);
    assert!(text.lines().all(|line| line.len() < 600));
}

#[test]
fn generated_symbols_avoid_public_pins_declared_before_or_after_their_use() {
    let output = build(json!({"format":typed::FORMAT,"top":"Shift","modules":[{
        "name":"Shift","items":[
            {"op":"input","name":"_circt_2","type":{"kind":"uint","width":8}},
            {"op":"input","name":"amount","type":{"kind":"uint","width":11}},
            {"op":"prim","name":"dshlw","args":[0,1]},
            {"op":"output","name":"_circt_2_","type":{"kind":"uint"}},
            {"op":"output","name":"q","type":{"kind":"uint"}}
        ],
        "body":[{"op":"connect","dst":3,"src":2},{"op":"connect","dst":4,"src":2}]
    }]}))
    .unwrap();
    let text = output["firrtl"].as_str().unwrap();
    assert!(text.contains("output _circt_2_: UInt<8>"));
    assert!(text.contains("node _circt_2__ = dshlw(_circt_2, amount)"));
    assert_eq!(text.matches("dshlw(").count(), 1);
}

#[test]
fn write_priority_matches_numeric_order_across_ten_ports() {
    let writers = (0..11)
        .map(|i| json!({"memory":"ram","clock":"clk","addr":0,"data":i+1,"enable":2}))
        .collect::<Vec<_>>();
    let values = (0..12)
        .map(|i| json!({"literal":[4,i.to_string()]}))
        .collect::<Vec<_>>();
    let (_, text) = replay(json!({"top":"Ports","modules":[{
        "name":"Ports","ports":[{"name":"clk","direction":"in","width":1}],
        "memories":[{"name":"ram","width":4,"depth":4}],
        "exprs":values,"write_ports":writers
    }]}));
    let writers = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("writer => "))
        .collect::<Vec<_>>();
    assert_eq!(writers.len(), 11);
    assert!(writers.is_sorted());
    for (i, name) in writers.iter().enumerate() {
        assert!(text.contains(&format!("connect ram.{name}.data, UInt<4>({})", i + 1)));
    }
}

#[test]
fn a_rom_image_uses_one_typed_bank_instead_of_an_item_per_word() {
    let mut module = Module::new("Lookup");
    module.port("a", Direction::In, 16);
    module.port("q", Direction::Out, 7);
    module.memories.push(circt_builder::Memory {
        name: "table".into(),
        width: 7,
        depth: 65_536,
        initial_data: vec!["-1".into(), "129".into()],
    });
    let addr = module.expr(Expr::Signal(16, "a".into()));
    let word = module.expr(Expr::MemoryRead(7, "table".into(), addr));
    module.connect("q", word);
    let (graph, _) = Circuit::new("Lookup", vec![module]).into_typed().unwrap();
    let table = &graph.modules[0];
    assert!(table.items.len() < 16);
    let image = table
        .items
        .iter()
        .find_map(|i| match &i.operation {
            Operation::Memory {
                initial: Some(data),
                ..
            } => Some(data),
            _ => None,
        })
        .unwrap();
    assert_eq!(image.len(), 65_536);
    assert_eq!(image[0], "127");
    assert_eq!(image[1], "1");
    assert_eq!(image[65_535], "0");
}
