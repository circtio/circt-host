//! Baselines captured with the Ruby compiler and firtool-1.143.0 before
//! removing its lowering, map and plan writers. Keep printed MLIR and source
//! maps readable. Compare exact binary results without vendoring a model.
use circt_backends::{Design, Toolchain};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::{env, fs};

#[test]
fn replay_pinned_compiler_artifacts() {
    let tools = Toolchain::new(env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN"));
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    for name in ["Bridge", "Mem"] {
        let read = |ext: &str| fs::read_to_string(golden.join(format!("{name}.{ext}"))).unwrap();
        let source = read("fir");
        let design = Design::from_firrtl(&tools, &source, None, false).unwrap();
        assert_eq!(design.firrtl(), Some(source.as_str()));
        assert_eq!(std::str::from_utf8(design.mlir()).unwrap(), read("mlir"));
        let map = design.source_map(&Default::default()).unwrap();
        assert_eq!(serde_json::to_string(&map).unwrap(), read("map"));
        assert_eq!(
            format!("{:x}", Sha256::digest(design.bytecode())),
            read("bc.sha256").trim()
        );
        let plan = design.plan(&"0".repeat(64)).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(plan)),
            read("rhdp.sha256").trim()
        );
        assert!(!design.flat("").unwrap().ports.is_empty());
        assert_eq!(design.local_modules().unwrap().len(), 1);
    }
}
