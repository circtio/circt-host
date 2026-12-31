//! A fake circt-opt counts verifications without depending on compiler timings.
use circt_backends::{Toolchain, RELEASE};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::{env, fs};

fn install(path: &Path, release: &str) {
    let tool = format!(
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo "CIRCT {release}"; exit 0; fi
printf . >> calls
read -r input
case "$input" in
  invalid) echo bad-module >&2; exit 1 ;;
  malformed) echo invalid-bytecode; exit 0 ;;
esac
printf 'ML\357R%s' "$0"
case "$input" in
  big*) /bin/dd if=/dev/zero bs=1048576 count=8 2>/dev/null ;;
  huge) /bin/dd if=/dev/zero bs=1048576 count=16 2>/dev/null ;;
esac
"#
    );
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, tool).unwrap();
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(tmp, path).unwrap();
}

fn calls() -> u64 {
    fs::metadata("calls").unwrap().len()
}

#[test]
fn verification_cache() {
    // Keep PATH and all mock tool changes private to this test process.
    if env::var_os("CIRCT_TEST_VERIFY_CACHE").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let status = Command::new(env::current_exe().unwrap())
            .current_dir(root)
            .env("CIRCT_TEST_VERIFY_CACHE", "1")
            .env(
                "PATH",
                env::join_paths([root.join("a"), root.join("b")]).unwrap(),
            )
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    fs::create_dir("a").unwrap();
    fs::create_dir("b").unwrap();
    let tools = Toolchain::new(".");
    let primary = Path::new("a/circt-opt");
    let fallback = Path::new("b/circt-opt");
    install(primary, RELEASE);
    fs::hard_link(primary, fallback).unwrap();
    let first = tools.verify(b"mod").unwrap();
    let mut copy = Toolchain::new(".").verify(b"mod").unwrap();
    assert_eq!(copy, first);
    copy.clear();
    assert_eq!(tools.verify(b"mod").unwrap(), first);
    assert_eq!(calls(), 1);
    // Both paths address the very same executable inode and timestamps.
    fs::rename("a", "hidden").unwrap();
    assert_ne!(tools.verify(b"mod").unwrap(), first);
    install(fallback, "firtool-0.0.0");
    assert!(tools.verify(b"mod").unwrap_err().contains("requires CIRCT"));
    install(fallback, RELEASE);
    tools.verify(b"mod").unwrap();
    assert_eq!(calls(), 3);
    fs::remove_file(fallback).unwrap();
    assert!(tools.verify(b"mod").unwrap_err().contains("is required"));
    fs::rename("hidden", "a").unwrap();

    for _ in 0..2 {
        assert!(tools.verify(b"invalid").unwrap_err().contains("bad-module"));
        assert!(tools.verify(b"malformed").is_err());
        let binary = b"ML\xefRsource";
        assert_eq!(tools.verify(binary).unwrap(), binary);
    }
    assert_eq!(calls(), 8);

    // In a full cache, the recently reused entry survives the next insertion.
    for i in 0..128 {
        tools.verify(i.to_string().as_bytes()).unwrap();
    }
    let count = calls();
    for input in ["0", "128", "0", "1"] {
        tools.verify(input.as_bytes()).unwrap();
    }
    assert_eq!(calls(), count + 2);

    // Two 8 MiB payloads plus headers exceed the 16 MiB byte budget.
    for input in ["big1", "big2", "big1", "huge", "huge", "big1"] {
        tools.verify(input.as_bytes()).unwrap();
    }
    assert_eq!(calls(), count + 7);
}
