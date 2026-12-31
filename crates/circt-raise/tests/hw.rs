//! Source planning never needs a bundled CIRCT installation.
use serde_json::{json, Value};

fn plan(module: Value) -> Value {
    circt_raise::request("raise.hw", json!({"module":module})).unwrap()
}

#[test]
fn select_the_previous_value_for_a_missing_branch() {
    let result = plan(json!({
        "name":"Guard",
        "ports":[{"name":"q","direction":"out","width":8}],
        "exprs":[{"signal":[1,"en"]},{"signal":[4,"d"]}],
        "processes":[{"clock":"clk","statements":[{"when":{"condition":0,"then":[{"assign":{"target":"q","expr":1}}]}}]}]
    }));
    assert_eq!(
        result["generated"],
        json!([
            {"signal":[8,"q"]},{"resize":[8,1]},{"mux":[8,0,3,2]}
        ])
    );
    assert_eq!(result["groups"][0]["assignments"], json!({"q":4}));
    assert_eq!(result["missing_outputs"], json!([]));
}

#[test]
fn preserve_ordinary_data_mux_and_remove_only_matching_reset() {
    let module = json!({
        "name":"State","exprs":[{"signal":[1,"reset_n"]},{"signal":[100,"next"]},
            {"literal":[100,"1267650600228229401496703205375"]},{"mux":[100,0,1,2]}],
        "processes":[{"clock":"clk","reset":"reset_n","reset_active_low":true,
                      "reset_values":{"r":"-1","s":"0"},"statements":[
                          {"assign":{"target":"r","expr":3}},
                          {"assign":{"target":"s","expr":3}}
                      ]}]
    });
    let result = plan(module);
    assert_eq!(result["groups"][0]["assignments"], json!({"r":1,"s":3}));
}

#[test]
fn bridge_names_avoid_real_signals_and_memory_routes_drive_outputs() {
    let result = plan(json!({
        "name":"Parent",
        "ports":[{"name":"q","direction":"out","width":8},{"name":"y","direction":"out","width":1}],
        "nets":[{"name":"u__d__bridge","width":1}],
        "exprs":[{"literal":[1,"0"]},{"signal":[3,"addr"]}],
        "instances":[{"name":"u","module_name":"Child","connections":{"d":0,"y":"y"}}],
        "memories":[{"name":"m","width":8,"depth":8}],
        "sync_read_ports":[{"memory":"m","clock":"clk","addr":1,"data":"q"}]
    }));
    assert_eq!(result["routes"][0]["signal"], "u__d__bridge_2");
    assert_eq!(result["reads"][0]["address"], "m__read_addr_0");
    assert_eq!(result["bridges"][1]["expr"], 1);
    assert_eq!(result["missing_outputs"], json!([]));
}

#[test]
fn reject_a_forward_expression_reference_before_rewriting() {
    let bad = circt_raise::request(
        "raise.hw",
        json!({"module":{
            "name":"Bad","exprs":[{"resize":[1,0]}]
        }}),
    );
    assert!(bad.is_err());
}
