//! Resolve a single, complete toolchain. Never link against a system LLVM.
use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

const RELEASE: &str = "firtool-1.162.0";

fn main() {
    println!("cargo:rerun-if-env-changed=CIRCT_ROOT");
    let root = match env::var_os("CIRCT_ROOT") {
        Some(root) => PathBuf::from(root),
        None => {
            println!("cargo:rerun-if-env-changed=PATH");
            let tool = env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("circt-opt"))
                .find(|path| path.is_file())
                .expect("Set CIRCT_ROOT to the shared firtool-1.162.0 prefix");
            fs::canonicalize(tool)
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_owned()
        }
    };
    let root = fs::canonicalize(&root).unwrap_or_else(|e| panic!("{}: {e}", root.display()));
    let tool = root.join("bin/circt-opt");
    let info = Command::new(&tool)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("{}: {e}", tool.display()));
    let version = String::from_utf8_lossy(&info.stdout);
    let matches = version
        .lines()
        .filter_map(|line| line.trim().strip_prefix("CIRCT "))
        .any(|v| v == RELEASE || v.starts_with(&format!("{RELEASE}-")));
    assert!(
        info.status.success() && matches,
        "Expected {RELEASE} at {}, got {version}",
        tool.display()
    );
    println!("cargo:rerun-if-changed={}", tool.display());
    println!("cargo:rerun-if-changed=wrapper.h");
    for line in include_str!("wrapper.h").lines() {
        if let Some(name) = line
            .strip_prefix("#include <")
            .and_then(|s| s.strip_suffix('>'))
        {
            let header = root.join("include").join(name);
            assert!(
                header.is_file(),
                "Missing CIRCT header {}",
                header.display()
            );
            println!("cargo:rerun-if-changed={}", header.display());
        }
    }
    let lib = root.join("lib");
    let suffix = match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") => "so",
        Ok("macos") => "dylib",
        _ => panic!("CIRCT workers require the Linux or macOS shared distribution"),
    };
    println!("cargo:rustc-link-search=native={}", lib.display());
    for name in [
        "CIRCTCAPIHW",
        "CIRCTCAPIComb",
        "CIRCTCAPIArc",
        "CIRCTCAPISeq",
        "CIRCTCAPISV",
        "CIRCTCAPILLHD",
        "CIRCTCAPIMoore",
        "CIRCTCAPIFIRRTL",
        "CIRCTCAPICHIRRTL",
        "CIRCTCAPISynth",
        "CIRCTCAPIDebug",
        "CIRCTCAPIVerif",
        "CIRCTCAPISim",
        "CIRCTCAPILTL",
        "CIRCTCAPIOM",
        "CIRCTCAPIEmit",
        "MLIRCAPIIR",
        "MLIRCAPIArith",
        "MLIRCAPIControlFlow",
        "MLIRCAPIFunc",
        "MLIRCAPISCF",
        "CIRCTCAPIConversion",
        "MLIRCAPIConversion",
        "MLIRCAPITransforms",
        "CIRCTCAPIFirtool",
    ] {
        let path = lib.join(format!("lib{name}.{suffix}"));
        assert!(
            path.is_file(),
            "Missing {RELEASE} library {}",
            path.display()
        );
        println!("cargo:rerun-if-changed={}", path.display());
        println!("cargo:rustc-link-lib=dylib={name}");
    }
}
