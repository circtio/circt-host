use circt_builder::build;
use serde_json::{json, Value};

fn design() -> Value {
    json!({"format":"circt.construction.v2","top":"Dut","layers":[{"name":"Debug","style":"inline"}],
    "modules":[
      {"name":"Inv", "external":{"defname":"Invert","parameters":{"N":4},"inline":"module Invert #(parameter N=4) (input [N-1:0] a,output [N-1:0] y); assign y = ~a; endmodule\n"},
       "items":[{"op":"input","name":"a","type":{"kind":"uint","width":4}},
                {"op":"output","name":"y","type":{"kind":"uint","width":4}}]},
      {"name":"Dut","objects":[{"name":"board","class":"Metadata","fields":{
           "id":{"kind":"integer","value":"12345678901234567890123456"},
           "tag":{"kind":"string","value":"demo"}
      }}],"items":[
        {"op":"input","name":"a","type":{"kind":"uint","width":4}},
        {"op":"input","name":"clock","type":{"kind":"clock"}},
        {"op":"output","name":"out","type":{"kind":"uint","width":4}},
        {"op":"instance","name":"u","module":"Inv"},
        {"op":"field","arg":3,"name":"a"},
        {"op":"field","arg":3,"name":"y"},
        {"op":"wire","name":"observe","type":{"kind":"probe","element":{"kind":"uint","width":4}}},
        {"op":"probe","arg":0},
        {"op":"read_probe","arg":6},
        {"op":"intrinsic","name":"circt_sizeof","type":{"kind":"uint","width":32},"args":[8]},
        {"op":"literal","type":{"kind":"bool"},"value":"1"}
      ], "body":[
        {"op":"define","dst":6,"src":7},
        {"op":"connect","dst":4,"src":0},
        {"op":"connect","dst":2,"src":5},
        {"op":"layer","name":"Debug","body":[{"op":"verify","kind":"cover","name":"seen","clock":1,"enable":10,"predicate":10}]}
      ]}]})
}

#[test]
fn structured_external_probe_layer_and_properties() {
    let f = build(design()).unwrap();
    let text = f["firrtl"].as_str().unwrap();
    for line in [
        "BlackBoxInlineAnno",
        "extmodule Inv",
        "defname = Invert",
        "parameter N = 4",
        "wire observe: Probe<UInt<4>>",
        "define observe = probe(a)",
        "node _circt_8 = read(observe)",
        "intrinsic(circt_sizeof : UInt<32>, _circt_8)",
        "class Metadata",
        "Integer(12345678901234567890123456)",
        "layerblock Debug:",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
}

#[test]
fn rejects_ambiguous_or_unsafe_extensions() {
    for (path, v) in [
        ("/layers/0/name", json!("other")),
        ("/layers/0/style", json!("raw")),
        ("/modules/0/external/defname", json!("../foo")),
        ("/modules/1/objects/0/fields/id/value", json!("1)\\n")),
        ("/modules/1/items/9/name", json!("bad, i)")),
        ("/modules/1/items/7/arg", json!(44)),
    ] {
        let mut g = design();
        *g.pointer_mut(path).unwrap() = v;
        assert!(build(g).is_err(), "accepted {path}");
    }
}

#[test]
fn decimal_metadata_round_trips_through_the_host_byte_boundary() {
    let mut graph = design();
    graph["modules"][1]["tests"] = json!([{
        "kind":"simulation","name":"Smoke","params":{"inputs":[1,{"weight":1.5}]}
    }]);
    graph["modules"][0]["external"]["parameters"]["GAIN"] = json!(-0.125);
    graph["modules"][0]["external"]["parameters"]["WIDE"] =
        json!({"integer":"1208925819614629174706176"});
    graph["modules"][1]["objects"][0]["fields"]["scale"] = json!({"kind":"double","value":2.25});
    let bytes = serde_json::to_vec(&graph).unwrap();
    let text = build(graph).unwrap();
    let data: Value = serde_json::from_slice(&circt_builder::build_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(text, data);
    let source = text["firrtl"].as_str().unwrap();
    for expected in [
        "weight = 1.5",
        "parameter GAIN = -0.125",
        "parameter WIDE = 1208925819614629174706176",
        "Double(2.25)",
    ] {
        assert!(source.contains(expected), "{expected}: {source}");
    }
}
