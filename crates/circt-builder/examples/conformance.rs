//! Cross-check the typed Rust and language-neutral construction APIs against
//! the published circt-conformance checkout supplied on the command line.
use circt_builder::{build, specialize, typed, Circuit, Hierarchy};
use serde::Deserialize;
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::path::PathBuf;

#[derive(Deserialize)]
struct Corpus {
    format: String,
    firrtl: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    request: Value,
    files: Vec<String>,
    latches: Vec<String>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("Pass the circt-conformance directory")?,
    );
    let binding: Value = serde_json::from_slice(&fs::read(dir.join("specialization.json"))?)?;
    assert_eq!(binding["format"], "circt.conformance.specialization.v1");
    let hierarchy: Hierarchy = serde_json::from_value(binding["request"].clone())?;
    let request = specialize(binding["request"].clone())?;
    assert_eq!(serde_json::to_value(hierarchy.names()?)?, binding["names"]);
    assert_eq!(request["names"], binding["names"]);
    println!("Verified specialization symbols through Rust and the specialize request");

    let corpus: Corpus = serde_json::from_slice(&fs::read(dir.join("construction.json"))?)?;
    assert_eq!(corpus.format, "circt.conformance.construction.v1");
    assert_eq!(corpus.firrtl, circt_builder::FIRRTL_VERSION);
    assert!(!corpus.cases.is_empty());
    for case in corpus.cases {
        let circuit: Circuit = serde_json::from_value(case.request.clone())?;
        let name = circuit.top.clone();
        let (graph, labels) = circuit.into_typed()?;
        assert_eq!(graph.format, typed::FORMAT);
        assert_eq!(labels, case.latches);
        let direct = build(serde_json::to_value(&graph)?)?;
        let typed = graph.emit()?;
        let batched = build(case.request)?;
        assert_eq!(
            typed.firrtl,
            fs::read_to_string(dir.join("construction").join(format!("{name}.fir")))?
        );
        assert_eq!(typed.files, case.files);
        assert_eq!(batched["construction"], typed::FORMAT);
        assert_eq!(direct, batched);
        assert_eq!(batched["latches"], serde_json::to_value(case.latches)?);
        assert_eq!(batched["files"], serde_json::to_value(case.files)?);
        assert_eq!(batched["firrtl"], typed.firrtl);
        println!("Verified {name} through the typed Rust API and both construction formats");
    }
    Ok(())
}
