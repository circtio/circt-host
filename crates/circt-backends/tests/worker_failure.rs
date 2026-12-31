//! A dead subprocess must not leave the caller blocked writing a large input.
use circt_backends::{read_definitions, Toolchain};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn preserve_failure_over_broken_pipe_and_recover() {
    let root = tempfile::tempdir().unwrap();
    let tools = Toolchain::new(root.path());
    let args: &[&str] = &[];
    let missing = tools.host("inspect", args, b"").unwrap_err();
    assert!(missing.contains("Missing compiler worker"));
    let file = root.path().join("circt-host");
    fs::write(&file, "#!/bin/sh\necho worker-diagnostic >&2\nexit 23\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let err = tools
        .host("inspect", args, &vec![0_u8; 1024 * 1024])
        .unwrap_err();
    assert!(err.contains("worker-diagnostic"), "{err}");
    fs::write(&file, "#!/bin/sh\ncat\n").unwrap();
    let bytes = tools.host("inspect", args, b"invalid").unwrap();
    assert_eq!(bytes, b"invalid");
    assert!(read_definitions(&bytes).is_err());
}

#[test]
fn malformed_protocol_counts_never_allocate_a_claimed_array() {
    let mut response = Vec::from(11_u32.to_le_bytes());
    response.extend(b"RHDL-CAPI-4");
    response.extend(u32::MAX.to_le_bytes());
    assert!(read_definitions(&response)
        .unwrap_err()
        .contains("record count"));
}
