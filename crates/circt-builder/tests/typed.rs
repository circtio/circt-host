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
    let mut image = g.clone();
    image["modules"][0]["items"][4]["initial"] = json!(vec!["239"; 16]);
    let built = build(image.clone()).unwrap();
    let text = built["firrtl"].as_str().unwrap();
    assert!(text.contains(&format!("circt_rb_preset_v1_128_{}", "ef".repeat(16))));
    assert_eq!(text.matches("circt_rb_preset_v1_").count(), 1);
    assert!(text.contains("bank[addr]"));
    for words in [
        json!([]),
        json!(["1"]),
        json!(vec!["256"; 16]),
        json!(vec!["x"; 16]),
    ] {
        image["modules"][0]["items"][4]["initial"] = words;
        assert!(build(image.clone()).is_err());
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

#[test]
fn named_domains_are_defined_before_associations_and_casts_are_checked() {
    let graph = json!({
        "format":"circt.construction.v2","top":"Domains",
        "modules":[{"name":"Domains","domains":[
            {"name":"source","class":"Supply","signals":[0],"fields":{"volts":{"kind":"integer","value":"1"}}},
            {"name":"dest","class":"Supply","signals":[1],"fields":{"volts":{"kind":"integer","value":"2"}}}
        ], "items":[
            {"op":"input","name":"a","type":{"kind":"uint","width":6}},
            {"op":"output","name":"b","type":{"kind":"uint"}},
            {"op":"domain_cast","arg":0,"domains":["dest"]}
        ], "body":[{"op":"connect","dst":1,"src":2}]}]
    });
    let built = build(graph.clone()).unwrap();
    let fir = built["firrtl"].as_str().unwrap();
    assert!(fir.find("Domain of Supply").unwrap() < fir.find("input a:").unwrap());
    assert_eq!(fir.matches("domain Supply:").count(), 1);
    assert!(fir.contains("domain_define _circt_domain_dest = dest"));
    assert!(fir.contains("output b: UInt<6> domains [_circt_domain_dest]"));
    assert!(fir.contains("unsafe_domain_cast(a, dest)"));
    for (path, value) in [
        ("/domains/0/name", json!("dest")),
        ("/domains/1/class", json!("Bad name")),
        ("/domains/0/signals", json!([2])),
        (
            "/domains/0/fields/volts",
            json!({"kind":"string","value":"one"}),
        ),
        ("/items/2/domains", json!(["undeclared"])),
        ("/items/2/domains", json!([])),
    ] {
        let mut bad = graph.clone();
        *bad["modules"][0].pointer_mut(path).unwrap() = value;
        assert!(build(bad).is_err(), "accepted {path}");
    }
}

#[test]
fn aggregate_presets_split_writes_from_reads_and_reject_truncation() {
    let graph = json!({
        "format":"circt.construction.v2","top":"State",
        "modules":[{"name":"State","items":[
            {"op":"input","name":"clk","type":{"kind":"clock"}},
            {"op":"input","name":"data","type":{"kind":"sint","width":5}},
            {"op":"reg","name":"s","clock":0,"type":{"kind":"vec","length":2,
                "element":{"kind":"sint","width":5}},"preset":["-2","15"]},
            {"op":"at","arg":2,"index":1},
            {"op":"output","name":"q","type":{"kind":"sint","width":5}}
        ],"body":[{"op":"connect","dst":3,"src":1},{"op":"connect","dst":4,"src":3}]}]
    });
    let built = build(graph.clone()).unwrap();
    let fir = built["firrtl"].as_str().unwrap();
    assert!(fir.contains("circt_rb_preset_v1_5_1e"));
    assert!(fir.contains("circt_rb_preset_v1_5_f"));
    assert!(fir.contains("connect _circt_next_s[1], data"));
    assert!(fir.contains("connect q, s[1]"));
    for bad in [
        json!([]),
        json!(["1"]),
        json!(["0", "1", "2"]),
        json!(["-17", "0"]),
        json!(["0", "16"]),
    ] {
        let mut copy = graph.clone();
        copy["modules"][0]["items"][2]["preset"] = bad;
        assert!(build(copy).is_err());
    }
}

#[test]
fn file_operations_validate_destinations_and_retain_sampled_arguments() {
    let mut g = sample();
    let stmts = g["modules"][0]["body"].as_array_mut().unwrap();
    stmts.push(
        json!({"op":"verify","kind":"printf","name":"trace","clock":0,"enable":1,
        "file":"log%0d","file_args":[1],"message":"sum=%0d\n","args":[5]}),
    );
    stmts.push(
        json!({"op":"verify","kind":"flush","name":"drain","clock":0,"enable":1,
        "file":"log%0d","file_args":[1]}),
    );
    let result = build(g.clone()).unwrap();
    let firrtl = result["firrtl"].as_str().unwrap();
    assert!(
        firrtl.contains("fprintf(clock, reset, \"log%0d\", reset, \"sum=%0d\\n\", sum) : trace")
    );
    assert!(firrtl.contains("fflush(clock, reset, \"log%0d\", reset)\n"));
    for (key, bad) in [
        ("file", json!(null)),
        ("file_args", json!([90])),
        ("message", json!("unexpected")),
        ("file", json!("")),
    ] {
        let mut invalid = g.clone();
        invalid["modules"][0]["body"][3][key] = bad;
        assert!(build(invalid).is_err(), "accepted bad flush {key}");
    }
}

#[test]
fn public_children_and_dedup_groups_are_explicit() {
    let mut g = sample();
    g["modules"][0]["public"] = json!(true);
    g["modules"][0]["annotations"] = json!([{"kind":"dedup_group","group":"timers"}]);
    g["top"] = json!("Top");
    g["modules"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"Top","items":[]}));
    let result = build(g).unwrap();
    let firrtl = result["firrtl"].as_str().unwrap();
    assert!(firrtl.contains("public module Accum:"));
    assert!(firrtl.contains("firrtl.transforms.DedupGroupAnnotation"));
    assert!(firrtl.contains("timers"));
}

#[test]
fn raw_and_wide_parameters_are_escaped() {
    let mut g = sample();
    let ext = json!({"name":"IP", "items":[], "external":{"defname":"IP",
        "parameters":{"MASK":{"raw":"8'hab"},"DEPTH":{"integer":"18446744073709551617"}}}});
    g["modules"].as_array_mut().unwrap().push(ext);
    let result = build(g.clone()).unwrap();
    let firrtl = result["firrtl"].as_str().unwrap();
    assert!(firrtl.contains("parameter MASK = '8\\'hab'"));
    assert!(firrtl.contains("parameter DEPTH = 18446744073709551617"));
    for bad in [
        json!({"integer":"1.0"}),
        json!({"raw":"0\n    skip"}),
        json!({"raw":"a","integer":"2"}),
    ] {
        let mut invalid = g.clone();
        invalid["modules"][1]["external"]["parameters"]["MASK"] = bad;
        assert!(build(invalid).is_err());
    }
}

#[test]
fn test_markers_preserve_names_and_nested_run_parameters() {
    let mut g = sample();
    let tests = json!([
        {"kind":"formal","name":"Proof","params":{"bound":4}},
        {"kind":"simulation","name":"Short","params":{"runs":[17,"fast",{"limit":2.5}]}}
    ]);
    g["modules"][0]["tests"] = tests;
    let result = build(g.clone()).unwrap();
    let text = result["firrtl"].as_str().unwrap();
    assert!(text.contains("formal Proof of Accum :\n    bound = 4\n"));
    assert!(text.contains("simulation Short of Accum :\n    runs = [17, \"fast\", {limit = 2.5}]"));
    for bad in [
        json!({"name":"Proof"}),
        json!({"name":"Accum"}),
        json!({"params":{"bad-name":42}}),
        json!({"params":{"x":true}}),
    ] {
        let mut g = g.clone();
        for (k, v) in bad.as_object().unwrap() {
            g["modules"][0]["tests"][1][k] = v.clone();
        }
        assert!(build(g).is_err());
    }
}

#[test]
fn metadata_expressions_validate_operands_and_preserve_assertions() {
    let mut g = sample();
    let x = json!({"kind":"integer","value":"32"});
    let product = json!({"kind":"expression","op":"integer_mul","args":[x,x]});
    let check = json!({"kind":"expression","op":"prop_eq","args":[product,{"kind":"integer","value":"1024"}]});
    g["modules"][0]["objects"] =
        json!([{"name":"info","class":"Config","fields":{"size":product}}]);
    g["modules"][0]["property_assertions"] = json!([{"condition":check,"message":{"kind":"string","value":"wrong size"},"loc":["check.rb",4]}]);
    let output = build(g.clone()).unwrap();
    let text = output["firrtl"].as_str().unwrap();
    assert!(text.contains("propassert prop_eq(integer_mul(Integer(32), Integer(32)), Integer(1024)), String(\"wrong size\") @[check.rb 4:1]"));
    for bad in [
        json!({"kind":"expression","op":"integer_mul","args":[x]}),
        json!({"kind":"expression","op":"bool_or","args":[x,x]}),
        json!({"kind":"expression","op":"forged","args":[x,x]}),
        x.clone(),
    ] {
        let mut invalid = g.clone();
        invalid["modules"][0]["property_assertions"][0]["condition"] = bad;
        assert!(build(invalid).is_err());
    }
}

#[test]
fn object_paths_and_references_resolve_in_their_own_module() {
    let mut g = sample();
    let path = json!({"kind":"local_path","signal":"sum"});
    let object = json!({"kind":"reference","class":"Node","name":"node"});
    g["modules"][0]["objects"] = json!([
        {"name":"node","class":"Node","fields":{"local":path}},
        {"name":"info","class":"Info","fields":{"nodes":{"kind":"list","items":[object]}}}
    ]);
    let output = build(g.clone()).unwrap();
    assert!(output["firrtl"]
        .as_str()
        .unwrap()
        .contains("path(\"OMReferenceTarget:~Accum|Accum>sum\")"));
    for invalid in [
        json!({"kind":"local_path","signal":"missing"}),
        json!({"kind":"reference","class":"Node","name":"other"}),
        json!({"kind":"reference","class":"Bad","name":"node"}),
        json!({"kind":"reference","class":"Info","name":"info"}),
    ] {
        let mut bad = g.clone();
        bad["modules"][0]["objects"][1]["fields"]["nodes"]["items"][0] = invalid;
        assert!(build(bad).is_err());
    }
}
