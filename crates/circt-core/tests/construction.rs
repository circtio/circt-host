//! Typed construction, FIRRTL replay, wrappers and independent export.
//! The host CI builds the workers before running these tests.
use circt_core::{builder::Circuit, Context, Input};
use serde_json::{json, Value};

#[test]
fn a_named_rom_and_its_bindings_survive_typed_export_and_replay() -> Result<(), String> {
    let context = Context::new(std::env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN"));
    let graph: Circuit = serde_json::from_value(json!({
        "format":"circt.construction.v2","top":"Table","modules":[{
            "name":"Table","annotations":[{"kind":"parameter","name":"MASK","value":"-3"}],
            "items":[
                {"op":"input","name":"address","type":{"kind":"uint","width":2}},
                {"op":"output","name":"value","type":{"kind":"uint","width":7},"loc":["rom.rb",9]},
                {"op":"literal","type":{"kind":"bool"},"value":"0"},
                {"op":"prim","name":"asClock","args":[2]},
                {"op":"literal","type":{"kind":"bool"},"value":"1"},
                {"op":"memory","name":"words","type":{"kind":"uint","width":7},"depth":3,"initial":["1","127","1"]},
                {"op":"read","memory":5,"addr":0,"enable":4,"clock":3}
            ],"body":[{"op":"connect","dst":1,"src":6,"loc":["rom.rb",9]}]
        }]
    })).unwrap();
    let export = |target: &str| -> Result<String, String> {
        let request = json!({"target":target, "circuit":graph});
        let answer = context.request("typed.export", request.to_string().as_bytes())?;
        let response: Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(response["files"], json!(["rom.rb"]));
        Ok(response["text"].as_str().unwrap().to_owned())
    };
    let hw = export("hw_mlir")?;
    assert!(hw.contains("hw.bitcast"));
    assert!(hw.contains("rom.rb"));
    assert!(hw.contains("rhdl.memory = \"words\""));
    assert!(hw.contains("MASK"));
    assert!(!hw.contains("circt_rb_"));
    let rtl = export("system_verilog")?;
    assert!(rtl.contains("module Table"));
    assert!(!rtl.contains("circt_rb_"));

    let original = context.compile(Input::Typed(graph), None, false)?;
    let fir = original.firrtl().unwrap();
    let replay = context.compile(Input::Firrtl(fir), None, false)?;
    assert_eq!(original.bytecode(), replay.bytecode());
    let map = original.source_map(&Default::default())?;
    let producer = map["signals"]["value"][0].as_str().unwrap();
    let origins = map["operations"][producer]["origins"].as_array().unwrap();
    assert!(origins
        .iter()
        .any(|site| site["file"] == "rom.rb" && site["line"] == 9));
    assert_eq!(map, replay.source_map(&Default::default())?);
    let flat = original.flat("")?;
    assert_eq!(flat.memories[0].initial_data, ["1", "127", "1"]);

    let wrapper = json!({"format":"circt.construction.v2","top":"Board","modules":[{
        "name":"Board","items":[
            {"op":"input","name":"address","type":{"kind":"uint","width":2}},
            {"op":"output","name":"q","type":{"kind":"uint","width":7}},
            {"op":"instance","name":"rom","module":"Table"},
            {"op":"field","arg":2,"name":"address"},
            {"op":"field","arg":2,"name":"value"}
        ],"body":[{"op":"connect","dst":3,"src":0},{"op":"connect","dst":1,"src":4}]
    }]});
    let reply = original.wrap(wrapper.to_string().as_bytes())?;
    let linked: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(linked["construction"], "circt.construction.v2");
    assert!(linked["linked"].as_str().unwrap().contains("rom.rb"));
    Ok(())
}

#[test]
fn deliberate_latch_feedback_is_checked_and_never_automatically_enabled() -> Result<(), String> {
    let context = Context::new(std::env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN"));
    let mut graph = json!({"format":"circt.construction.v2","top":"Hold","modules":[{
        "name":"Hold","items":[
            {"op":"input","name":"en","type":{"kind":"bool"}},
            {"op":"input","name":"data","type":{"kind":"bool"}},
            {"op":"output","name":"q","type":{"kind":"bool"}},
            {"op":"prim","name":"mux","args":[0,1,2]}
        ],"body":[{"op":"connect","dst":2,"src":3}]
    }]});
    let compile = |circuit: &Value, flags| {
        context.compile(
            Input::Typed(serde_json::from_value(circuit.clone()).unwrap()),
            None,
            flags,
        )
    };
    assert!(compile(&graph, false).is_err());
    assert!(compile(&graph, true).is_err());
    graph["modules"][0]["annotations"] = json!([{"kind":"latch","signal":"q"}]);
    let checked = compile(&graph, false)?;
    let replay = context.compile(Input::Firrtl(checked.firrtl().unwrap()), None, true)?;
    assert_eq!(checked.bytecode(), replay.bytecode());
    let req = json!({"circuit":graph,"target":"hw_mlir"});
    let result: Value =
        serde_json::from_slice(&context.request("typed.export", req.to_string().as_bytes())?)
            .unwrap();
    assert!(result["text"].as_str().unwrap().contains("comb.mux"));
    graph["modules"][0]["items"][3] = json!({"op":"prim","name":"not","args":[2]});
    assert!(
        compile(&graph, false).is_err(),
        "an inverter loop is not a latch"
    );
    Ok(())
}

#[test]
fn wrapper_links_explicit_clock_casts_and_checks_fixed_import_parameters() -> Result<(), String> {
    let context = Context::new(std::env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN"));
    let block = br#"hw.module @Clocked<WIDTH: i32 = 8>(in %clk: !seq.clock, in %d: i8, out q: i8, out echo: !seq.clock) {
        %value = seq.compreg %d, %clk : i8
        hw.output %value, %clk : i8, !seq.clock
      }"#;
    let design = context.compile(Input::Mlir(block), Some("Clocked"), false)?;
    let mut graph = json!({"format":"circt.construction.v2","top":"Board","modules":[{
        "name":"Board","items":[
            {"op":"input","name":"clk","type":{"kind":"bool"}},
            {"op":"input","name":"d","type":{"kind":"uint","width":8}},
            {"op":"output","name":"q","type":{"kind":"uint","width":8}},
            {"op":"output","name":"echo","type":{"kind":"bool"}},
            {"op":"instance","name":"u","module":"Clocked","parameters":{"WIDTH":"8"}},
            {"op":"field","arg":4,"name":"clk"},
            {"op":"field","arg":4,"name":"d"},
            {"op":"field","arg":4,"name":"q"},
            {"op":"field","arg":4,"name":"echo"},
            {"op":"prim","name":"asClock","args":[0]},
            {"op":"prim","name":"asUInt","args":[8]}
        ],"body":[{"op":"connect","dst":5,"src":9},{"op":"connect","dst":6,"src":1},
                  {"op":"connect","dst":2,"src":7},{"op":"connect","dst":3,"src":10}]
    }]});
    let answer: Value =
        serde_json::from_slice(&design.wrap(graph.to_string().as_bytes())?).unwrap();
    let linked = answer["linked"].as_str().unwrap();
    for fragment in [
        "seq.to_clock",
        "seq.from_clock",
        "@Clocked<WIDTH: i32 = 8>",
        "seq.compreg",
    ] {
        assert!(linked.contains(fragment), "{linked}");
    }
    graph["modules"][0]["items"][4]["parameters"]["WIDTH"] = json!("16");
    assert!(design
        .wrap(graph.to_string().as_bytes())
        .unwrap_err()
        .contains("Clocked.WIDTH is fixed at 8"));
    Ok(())
}
