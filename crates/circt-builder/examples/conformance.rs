//! Cross-check Rust and the byte-oriented host request against the published
//! construction corpus, or against the workspace's recorded board batches.
use circt_builder::{build_bytes, Circuit, FIRRTL_VERSION, FORMAT};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::error::Error;
use std::fs;
use std::path::PathBuf;

#[derive(Deserialize)]
struct Corpus<'a> {
    format: String,
    firrtl: String,
    #[serde(borrow)]
    cases: Vec<Case<'a>>,
}

#[derive(Deserialize)]
struct Case<'a> {
    #[serde(borrow)]
    request: &'a RawValue,
    files: Vec<String>,
    latches: Vec<String>,
}

#[derive(Deserialize)]
struct Response {
    construction: String,
    firrtl: String,
    files: Vec<String>,
    latches: Vec<String>,
}

fn compare(name: &str, expected: &str, actual: &str) {
    if expected != actual {
        let prefix = expected
            .bytes()
            .zip(actual.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        panic!(
            "{name} changed FIRRTL at byte {prefix} ({} expected, {} emitted)",
            expected.len(),
            actual.len()
        );
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("Pass the circt-conformance directory")?,
    );
    let bytes = fs::read(dir.join("construction.json"))?;
    let corpus: Corpus = serde_json::from_slice(&bytes)?;
    assert_eq!(corpus.format, "circt.conformance.construction.v2");
    assert_eq!(corpus.firrtl, FIRRTL_VERSION);
    assert!(!corpus.cases.is_empty());
    for case in corpus.cases {
        let request = case.request.get().as_bytes();
        let circuit: Circuit = serde_json::from_slice(request)?;
        let name = circuit.top.clone();
        let typed = circuit.emit()?;
        let expected = fs::read_to_string(dir.join("construction").join(format!("{name}.fir")))?;
        compare(&name, &expected, &typed.firrtl);
        assert_eq!(typed.files, case.files);
        assert_eq!(typed.latches, case.latches);
        drop(typed);

        let host: Response = serde_json::from_slice(&build_bytes(request)?)?;
        assert_eq!(host.construction, FORMAT);
        assert_eq!(host.files, case.files);
        assert_eq!(host.latches, case.latches);
        compare(&name, &expected, &host.firrtl);
        println!("Verified {name} through Rust and the typed host request");
    }
    Ok(())
}
