//! Cross-check the typed Rust and language-neutral construction APIs against
//! the published circt-conformance checkout supplied on the command line.
use circt_builder::{build, Circuit};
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
    let corpus: Corpus = serde_json::from_slice(&fs::read(dir.join("construction.json"))?)?;
    assert_eq!(corpus.format, "circt.conformance.construction.v1");
    assert_eq!(corpus.firrtl, circt_builder::FIRRTL_VERSION);
    assert!(!corpus.cases.is_empty());
    for case in corpus.cases {
        let circuit: Circuit = serde_json::from_value(case.request.clone())?;
        let name = circuit.top.clone();
        let typed = circuit.emit()?;
        let batched = build(case.request)?;
        assert_eq!(
            typed.firrtl,
            fs::read_to_string(dir.join("construction").join(format!("{name}.fir")))?
        );
        assert_eq!(typed.files, case.files);
        assert_eq!(typed.latches, case.latches);
        assert_eq!(serde_json::to_value(&typed)?, batched);
        println!("Verified {name} through Rust and the build request");
    }
    Ok(())
}
