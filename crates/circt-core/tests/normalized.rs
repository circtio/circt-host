//! Exercise both native compilation inputs and the independent export path.
//! The host CI builds the workers before running these tests.
use circt_core::{builder::Circuit, Context, Input};
use serde_json::{json, Value};

#[test]
fn a_named_rom_and_its_bindings_survive_typed_export_and_replay() -> Result<(), String> {
    let context = Context::new(std::env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN"));
    let module = json!({
        "name":"Table", "parameters":[["MASK","-3"]],
        "ports":[{"name":"address","direction":"in","width":2},
                 {"name":"value","direction":"out","width":7}],
        "memories":[{"name":"words","width":7,"depth":3,"initial_data":["1","-1","129"]}],
        "exprs":[{"signal":[2,"address"]},{"memory_read":[7,"words",0]}],
        "assigns":[{"target":"value","expr":1,"origin":["rom.rb",9]}]
    });
    let input = || {
        Circuit::new(
            "Table",
            vec![serde_json::from_value(module.clone()).unwrap()],
        )
    };
    let (graph, latches) = input().into_typed()?;
    assert!(latches.is_empty());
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

    let original = context.compile(Input::Builder(input()), None, false)?;
    let converted = context.compile(Input::Typed(graph), None, false)?;
    let fir = original.firrtl().unwrap();
    let replay = context.compile(Input::Firrtl(fir), None, false)?;
    assert_eq!(original.bytecode(), converted.bytecode());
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

    let wrapper = json!({"module":{
        "name":"Board",
        "ports":[{"name":"address","direction":"in","width":2},
                 {"name":"q","direction":"out","width":7}],
        "instances":[{"name":"rom","module_name":"Table",
                      "connections":{"address":"address", "value":"q"}}]
    }});
    let reply = original.wrap(wrapper.to_string().as_bytes())?;
    let linked: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(linked["construction"], "circt.construction.v2");
    assert!(linked["linked"].as_str().unwrap().contains("rom.rb"));
    Ok(())
}
