use circt_builder::build;
use serde_json::{json, Value};

fn sample() -> Value {
    json!({
        "format": "circt.construction.v2", "top":"Accum",
        "modules":[{"name":"Accum", "items":[
            {"op":"input","name":"clock","type":{"kind":"clock"}},
            {"op":"input","name":"reset","type":{"kind":"bool"}},
            {"op":"input","name":"a","type":{"kind":"sint","width":8}},
            {"op":"output","name":"q","type":{"kind":"sint"}},
            {"op":"literal","value":"0","type":{"kind":"sint","width":8}},
            {"op":"reg","name":"sum","type":{"kind":"sint","width":8},"clock":0,"reset":1,"init":4},
            {"op":"prim","name":"add_wrap","args":[5,2],"signed":true,"loc":["counter.rb",15]}
        ],"body":[{"op":"connect","dst":5,"src":6},{"op":"connect","dst":3,"src":5}]}]
    })
}

#[test]
fn typed_graph_preserves_signed_wrapping_reset_and_locations() {
    let result = build(sample()).unwrap();
    let text = result["firrtl"].as_str().unwrap();
    assert!(text.starts_with("FIRRTL version 7.0.0\ncircuit Accum:"));
    assert!(text.contains("output q: SInt<8>\n"));
    assert!(text.contains("regreset sum: SInt<8>, clock, reset, SInt<8>(0)"));
    assert!(text.contains("asSInt(tail(add(sum, a), 1)) @[counter.rb 15:1]"));
    assert_eq!(result["files"], json!(["counter.rb"]));
}

#[test]
fn reject_bad_shapes_names_arity_and_forward_ids() {
    for (path, value) in [
        ("/items/0/name", json!("invalid: Clock\n    input b")),
        ("/items/2/type/width", json!(0xffff_ffffu32)),
        ("/items/3/name", json!("a")),
        ("/items/4/value", json!("-129")),
        ("/items/6/name", json!("unknown")),
        ("/items/6/args", json!([6, 2])),
        ("/items/6/args", json!([1])),
        ("/items/6/loc", json!(["bad]\n", 1])),
        ("/body/0/dst", json!(4)),
        ("/body/0/src", json!(777)),
    ] {
        let mut graph = sample();
        *graph["modules"][0].pointer_mut(path).unwrap() = value;
        assert!(build(graph).is_err(), "accepted {path}");
    }
}

#[test]
fn typed_memories_keep_ports_and_forwarding_explicit() {
    let mut g = json!({
      "format":"circt.construction.v2","top":"RegFile",
      "modules":[{"name":"RegFile", "items":[
        {"op":"input","name":"clk","type":{"kind":"clock"}},
        {"op":"input","name":"addr","type":{"kind":"uint","width":4}},
        {"op":"input","name":"d","type":{"kind":"uint","width":8}},
        {"op":"input","name":"we","type":{"kind":"bool"}},
        {"op":"memory","name":"bank","type":{"kind":"uint","width":8},"depth":16,"sync":true,"read_under_write":"new"},
        {"op":"read","memory":4,"addr":1,"clock":0,"enable":3},
        {"op":"write","memory":4,"addr":1,"clock":0,"enable":3,"data":2},
        {"op":"output","name":"q","type":{"kind":"uint"}}
      ], "body":[{"op":"connect","dst":7,"src":5}]}]
    });
    let built = build(g.clone()).unwrap();
    let text = built["firrtl"].as_str().unwrap();
    assert!(text.contains("mem bank:"));
    assert!(text.contains("reg _circt_5: UInt<8>, clk"));
    assert!(text.contains("mux(and(we, eq(addr, addr)), d, bank.r0.data)"));
    assert!(text.contains("output q: UInt<8>"));
    for (field, v) in [
        ("/4/depth", json!(0)),
        ("/4/sync", json!(false)),
        ("/5/memory", json!(2)),
        ("/6/memory", json!(7)),
        ("/5/enable", json!(6)),
    ] {
        let mut bad = g.clone();
        *bad["modules"][0]["items"].pointer_mut(field).unwrap() = v;
        assert!(build(bad).is_err(), "accepted {field}");
    }
    g["modules"][0]["items"][4]["read_under_write"] = json!("undefined");
    assert!(build(g).unwrap()["firrtl"]
        .as_str()
        .unwrap()
        .contains("read-latency => 1"));
}

#[test]
fn clocked_verification_is_structured_and_located() {
    let mut g = sample();
    let action = json!({"op":"verify", "kind":"assert", "clock":0, "enable":1, "predicate":1,
                      "name":"limit", "message":"out of \"range\"\n", "loc":["verify.rb",9]});
    g["modules"][0]["body"].as_array_mut().unwrap().push(action);
    assert!(build(g.clone()).unwrap()["firrtl"]
        .as_str()
        .unwrap()
        .contains(
            "assert(clock, reset, reset, \"out of \\\"range\\\"\\n\") : limit @[verify.rb 9:1]"
        ));
    for (key, bad) in [
        ("name", json!("in ject")),
        ("kind", json!("probe")),
        ("predicate", json!(null)),
        ("enable", json!(999)),
        ("args", json!([1])),
    ] {
        let mut bad_graph = g.clone();
        bad_graph["modules"][0]["body"][2][key] = bad;
        assert!(build(bad_graph).is_err(), "accepted {key}");
    }
}
