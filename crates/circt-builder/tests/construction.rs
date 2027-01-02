//! The foreign boundary must accept the same typed items as native Rust.
use circt_builder::build;
use serde_json::{json, Value};

const FORMAT: &str = "circt.construction.v2";

fn leaf() -> Value {
    json!({"name":"Leaf","items":[
        {"op":"input","name":"d","type":{"kind":"uint","width":8}},
        {"op":"output","name":"q","type":{"kind":"uint","width":8},"loc":["leaf.rb", 12]}
    ],"body":[{"op":"connect","dst":1,"src":0,"loc":["leaf.rb",12]}],
    "annotations":[{"kind":"parameter","name":"Width","value":"8"}]})
}

fn parent() -> Value {
    json!({"name":"Board","items":[
        {"op":"input","name":"d","type":{"kind":"uint","width":8}},
        {"op":"output","name":"q","type":{"kind":"uint"}},
        {"op":"instance","name":"cell","module":"Leaf","loc":["board.rb",14]},
        {"op":"field","name":"d","arg":2},
        {"op":"field","name":"q","arg":2}
    ],"body":[{"op":"connect","dst":3,"src":0},{"op":"connect","dst":1,"src":4}]})
}

#[test]
fn only_versioned_typed_requests_reach_the_writer() {
    for input in [
        json!({"top":"Old","modules":[{"name":"Old","ports":[],"exprs":[]}]}),
        json!({"top":"Old","fragment":true,"modules":[{"name":"Old"}]}),
        json!({"top":"Old","header":{"names":["Old"],"annotations":[]}}),
        json!({"top":"Leaf","modules":[leaf()]}),
        json!({"format":"other","top":"Leaf","modules":[leaf()]}),
        json!({"format":FORMAT,"top":"Leaf","modules":[{"name":"Leaf","items":[],"exprs":[]}]}),
    ] {
        assert!(build(input.clone()).is_err(), "accepted {input}");
    }
}

#[test]
fn child_first_batches_preserve_types_annotations_files_and_inference() {
    let whole = build(json!({"format":FORMAT,"top":"Board","modules":[leaf(),parent()]})).unwrap();
    let a =
        build(json!({"format":FORMAT,"top":"Board","modules":[leaf()],"fragment":true})).unwrap();
    assert_eq!(a["interfaces"][0]["name"], "Leaf");
    let pins = &a["interfaces"][0]["type"]["fields"];
    assert_eq!(pins[0]["type"]["width"], 8);
    assert_eq!(pins[0]["flip"], true);
    assert_eq!(pins[1]["flip"], false);
    let b = build(json!({"format":FORMAT,"top":"Board","modules":[parent()],"fragment":true,"dependencies":a["interfaces"]})).unwrap();
    let header = build(json!({"format":FORMAT,"top":"Board","header":{"names":["Leaf","Board"],"annotations":a["annotations"]}})).unwrap();
    for payload in [&a, &b, &whole, &header] {
        assert_eq!(payload["construction"], FORMAT);
    }
    assert!(b["body"].as_str().unwrap().contains("output q: UInt<8>"));
    assert_eq!(whole["files"], json!(["leaf.rb", "board.rb"]));
    assert_eq!(a["files"], json!(["leaf.rb"]));
    assert_eq!(b["files"], json!(["board.rb"]));
    assert_eq!(
        format!(
            "{}{}\n{}",
            header["header"].as_str().unwrap(),
            a["body"].as_str().unwrap(),
            b["body"].as_str().unwrap()
        ),
        whole["firrtl"]
    );
}

#[test]
fn checked_batches_cannot_skip_missing_definitions_or_bypass_the_writer() {
    for input in [
        json!({"format":FORMAT,"top":"Board","fragment":true,"modules":[parent()]}),
        json!({"format":FORMAT,"top":"Board","fragment":true,"modules":[]}),
        json!({"format":FORMAT,"top":"Leaf","modules":[leaf()],"dependencies":[{"name":"Leaf","type":{"kind":"bundle","fields":[]}}]}),
        json!({"format":FORMAT,"top":"Leaf","fragment":true,"modules":[leaf()],"dependencies":[{"name":"Leaf","type":{"kind":"bundle","fields":[]}}]}),
        json!({"format":FORMAT,"top":"Board","fragment":true,"modules":[parent()],"dependencies":[{"name":"Leaf","type":{"kind":"uint","width":8}}]}),
        json!({"format":FORMAT,"top":"Board","header":{"names":["Board","Board"],"annotations":[]}}),
        json!({"format":FORMAT,"top":"Board","header":{"names":["Leaf"],"annotations":[]}}),
        json!({"format":FORMAT,"top":"Board","header":{"names":["Board"],"annotations":[{"class":"unknown","target":"~Board|Board"}]}}),
        json!({"format":FORMAT,"top":"Board","header":{"names":["Board"],"annotations":[]},"fragment":true}),
        json!({"format":FORMAT,"top":"Board","header":{"names":["Board"],"annotations":[]},"modules":[parent()]}),
    ] {
        assert!(build(input.clone()).is_err(), "accepted {input}");
    }
}

#[test]
fn an_explicit_latch_is_local_to_a_declared_output_or_wire() {
    let mut req = json!({"format":FORMAT,"top":"Gate","modules":[{"name":"Gate","items":[
        {"op":"input","name":"en","type":{"kind":"bool"}},
        {"op":"input","name":"d","type":{"kind":"bool"}},
        {"op":"output","name":"q","type":{"kind":"bool"}},
        {"op":"prim","name":"mux","args":[0,1,2]}
    ],"body":[{"op":"connect","dst":2,"src":3}]}]});
    assert_eq!(build(req.clone()).unwrap()["latches"], json!([]));
    req["modules"][0]["annotations"] = json!([{"kind":"latch","signal":"q"}]);
    let complete = build(req.clone()).unwrap();
    assert_eq!(complete["latches"], json!(["Gate.q"]));
    assert!(complete["firrtl"]
        .as_str()
        .unwrap()
        .contains("connect q, mux(en, d, q)"));
    req["fragment"] = json!(true);
    let part = build(req.clone()).unwrap();
    assert_eq!(part["latches"], complete["latches"]);
    for annotation in [
        json!([{"kind":"latch","signal":"missing"}]),
        json!([{"kind":"latch","signal":"en"}]),
        json!([{"kind":"latch","signal":"q"},{"kind":"latch","signal":"q"}]),
    ] {
        req["modules"][0]["annotations"] = annotation;
        assert!(build(req.clone()).is_err());
    }
}

#[test]
fn directional_connections_resolve_flipped_aggregate_paths_and_instance_pins() {
    let bus = json!({"kind":"bundle","fields":[
        {"name":"payload","type":{"kind":"uint","width":8}},
        {"name":"ready","type":{"kind":"bool"},"flip":true}
    ]});
    let mut request = json!({"format":FORMAT,"top":"Forward","modules":[{"name":"Forward","items":[
        {"op":"input","name":"in_bus","type":bus},{"op":"output","name":"out_bus","type":bus},
        {"op":"field","arg":0,"name":"payload"},{"op":"field","arg":1,"name":"payload"},
        {"op":"field","arg":0,"name":"ready"},{"op":"field","arg":1,"name":"ready"}
    ],"body":[{"op":"connect","dst":3,"src":2},{"op":"connect","dst":4,"src":5}]}]});
    assert!(build(request.clone()).is_ok());
    for dst in [2, 5] {
        request["modules"][0]["body"][0]["dst"] = json!(dst);
        assert!(
            build(request.clone()).is_err(),
            "accepted flipped destination {dst}"
        );
    }
    for dst in [0, 4] {
        let mut request = json!({"format":FORMAT,"top":"Board","modules":[leaf(),parent()]});
        request["modules"][1]["body"][0]["dst"] = json!(dst);
        assert!(
            build(request).is_err(),
            "accepted input/child output sink {dst}"
        );
    }
}

#[test]
fn packed_ram_images_are_single_presets_and_rom_metadata_survives_replay() {
    let mut req = json!({"format":FORMAT,"top":"Bank","modules":[{"name":"Bank","items":[
        {"op":"input","name":"clk","type":{"kind":"clock"}},
        {"op":"input","name":"addr","type":{"kind":"uint","width":2}},
        {"op":"input","name":"we","type":{"kind":"bool"}},
        {"op":"input","name":"d","type":{"kind":"uint","width":5}},
        {"op":"output","name":"q","type":{"kind":"uint","width":5}},
        {"op":"memory","name":"bank","type":{"kind":"uint","width":5},"depth":3,"initial":["17","9","27"]},
        {"op":"read","memory":5,"addr":1,"enable":2,"clock":0},
        {"op":"write","memory":5,"addr":1,"enable":2,"clock":0,"data":3}
    ],"body":[{"op":"connect","dst":4,"src":6}]}]});
    let ram = build(req.clone()).unwrap()["firrtl"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(ram.contains("circt_rb_preset_v1_15_6d31"), "{ram}");
    assert!(ram.contains("reg bank: UInt<5>[3], clk"));
    assert!(ram.contains("connect bank[addr], d"));
    req["modules"][0]["items"].as_array_mut().unwrap().pop();
    let rom = build(req.clone()).unwrap()["firrtl"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rom.contains("circt_rb_rom_v1_bank"));
    assert!(rom.contains("connect bank[2], UInt<5>(27)"));

    let bank = &mut req["modules"][0]["items"][5];
    bank.as_object_mut().unwrap().remove("initial");
    bank["depth"] = json!(32768);
    req["modules"][0]["items"][1]["type"]["width"] = json!(15);
    for sync in [false, true] {
        req["modules"][0]["items"][5]["sync"] = json!(sync);
        let result = build(req.clone()).unwrap();
        let fir = result["firrtl"].as_str().unwrap();
        assert!(fir.len() < 4096);
        assert!(fir.contains("circt_rb_rom_v1_bank"), "{fir}");
        assert!(fir.contains("wire bank: UInt<5>[32768]"));
        assert_eq!(fir.contains("reg "), sync);
    }
}

#[test]
fn a_specialized_implementation_can_leave_a_declared_bank_unused() {
    // A FIFO configuration may instantiate a vendor block in place of its
    // built-in storage. There are no active ports on the alternative bank.
    let mut graph = json!({"format":FORMAT, "top":"Fifo","modules":[{"name":"Fifo","items":[
        {"op":"input","name":"d","type":{"kind":"uint","width":8}},
        {"op":"memory","name":"ram","type":{"kind":"uint","width":8},"depth":16},
        {"op":"memory","name":"rom","type":{"kind":"uint","width":8},"depth":2,"initial":["3","4"]},
        {"op":"output","name":"q","type":{"kind":"uint","width":8}}
    ], "body":[{"op":"connect","dst":3,"src":0}]}]});
    let result = build(graph.clone()).unwrap();
    let fir = result["firrtl"].as_str().unwrap();
    assert!(fir.contains("connect q, d"));
    assert!(!fir.contains("ram") && !fir.contains("rom"), "{fir}");
    graph["modules"][0]["items"][2]["initial"][1] = json!("300");
    assert!(build(graph).is_err());
}

#[test]
fn shared_indexed_chains_are_linear_and_leave_later_port_names_free() {
    let count = 16_384;
    let mut items = vec![json!({"op":"input","name":"d","type":{"kind":"uint","width":9}})];
    for i in 0..count {
        items.push(json!({"op":"prim","name":"or","args":[i,i]}));
    }
    items.push(json!({"op":"output","name":"_circt_1","type":{"kind":"uint"}}));
    let mut req = json!({"format":FORMAT,"top":"Deep","modules":[{"name":"Deep",
        "items":items,"body":[{"op":"connect","dst":count + 1,"src":count}]}]});
    let data = serde_json::to_vec(&req).unwrap();
    let emitted: Value =
        serde_json::from_slice(&circt_builder::build_bytes(&data).unwrap()).unwrap();
    let firrtl = emitted["firrtl"].as_str().unwrap();
    assert_eq!(firrtl.matches("or(").count(), count);
    assert!(firrtl.contains("output _circt_1: UInt<9>"));
    assert!(!firrtl.contains("node _circt_1 ="));
    assert!(firrtl.len() < count * 128);

    // A reference to the item itself must fail before indexing the arena.
    req["modules"][0]["items"][1]["args"][1] = json!(1);
    assert!(build(req).is_err());
}
