use circt_raise::request;
use serde_json::json;

#[test]
fn malformed_typed_source_has_a_diagnostic() {
    let message = request(
        "raise.firrtl",
        json!({"root":{"name":"builtin.module","regions":[]}}),
    )
    .unwrap_err();
    assert!(message.contains("FIRRTL"), "{message}");
}

#[test]
fn unknown_operations_are_rejected() {
    let message = request("raise.unrecognized", json!({})).unwrap_err();
    assert!(message.contains("raise.unrecognized"), "{message}");
}

#[test]
fn reject_a_corrupt_named_operand_even_if_the_syntax_children_are_valid() {
    let source = json!({
        "bodies":[{
            "path":"Word","definition":"Word","position":["word.sv",1,1],
            "nodes":[{}, {"kind":"UnaryOp","fields":{"operand":1}}],
            "ports":[],"parameters":[],"symbols":[],"traversal":[1],"generate":[]
        }],
        "headers":{}
    });
    let message = request(
        "raise.verilog",
        json!({
            "top":"Word","root":".","source":source,"moore":{}
        }),
    )
    .unwrap_err();
    assert!(message.contains("Cycle in Slang syntax"), "{message}");
}
