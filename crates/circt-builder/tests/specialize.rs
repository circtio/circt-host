use circt_builder::{specialize, Hierarchy};
use serde_json::{json, Value};

fn tree() -> Value {
    json!({
        "top": 4,
        "modules": [
            {"name":"leaf","generator":"WidthCell","parameters":{"width":7,"enabled":true},"memory_data":{"ram":[5,6,7]}},
            {"name":"container","generator":"Container","children":{"unit":0}},
            {"name":"leaf","generator":"WidthCell","parameters":{"enabled":true,"width":8},"memory_data":{"ram":[5,6,7]}},
            {"name":"container","generator":"Container","children":{"unit":2}},
            {"name":"root","children":{"a":1,"b":3}}
        ]
    })
}

#[test]
fn existing_hierarchy_names_are_stable_and_include_child_bindings() {
    let expected = vec![
        "leaf__2aa4556b9151",
        "container__58f3781a2878",
        "leaf__a7178ae7acf1",
        "container__dcdf2a5114ba",
        "root",
    ];
    let typed: Hierarchy = serde_json::from_value(tree()).unwrap();
    assert_eq!(typed.names().unwrap(), expected);
    assert_eq!(specialize(tree()).unwrap(), json!({"names":expected}));

    let mut reordered = tree();
    reordered["modules"][0]["parameters"] = json!({"enabled":true,"width":7});
    assert_eq!(specialize(reordered).unwrap(), json!({"names":expected}));
    let mut changed = tree();
    changed["modules"][0]["memory_data"]["ram"][1] = json!(8);
    let names = specialize(changed).unwrap();
    for (index, previous) in expected.iter().enumerate() {
        assert_eq!(names["names"][index] == *previous, index >= 2);
    }
}

#[test]
fn specializations_reject_invalid_bindings_and_name_collisions() {
    let mut bad = tree();
    bad["modules"][1]["children"]["unit"] = json!(1);
    assert!(specialize(bad).unwrap_err().contains("container.unit"));
    let mut bad = tree();
    bad["modules"][2]["parameters"]["width"] = json!(7);
    assert!(specialize(bad)
        .unwrap_err()
        .contains("Conflicting CIRCT module names"));
    let mut bad = tree();
    bad["top"] = json!(12);
    assert!(specialize(bad).unwrap_err().contains("top"));
}
