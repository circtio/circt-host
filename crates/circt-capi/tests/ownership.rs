//! Use only the public ABI. Concurrent calls on one context never share a
//! reply buffer. Releasing the owner cannot invalidate any returned handles.
use circtio::*;
use std::{ptr, thread};

fn context() -> u64 {
    let dir = std::env::var("CIRCT_HOST_BIN").unwrap();
    let id = unsafe { circtio_context_create(dir.as_ptr(), dir.len()) };
    assert_ne!(id, 0);
    id
}

fn request(handle: u64, op: &str, payload: &[u8]) -> u64 {
    unsafe {
        circtio_request(
            handle,
            op.as_ptr(),
            op.len(),
            payload.as_ptr(),
            payload.len(),
        )
    }
}

fn result(id: u64) -> Vec<u8> {
    let mut bytes = vec![0; circtio_result_size(id)];
    let copied = unsafe { circtio_result_copy(id, bytes.as_mut_ptr(), bytes.len()) };
    assert_eq!(copied, bytes.len());
    assert_eq!(circtio_release(id), 1);
    bytes
}

#[test]
fn independent_replies_survive_release() {
    let context = context();
    let replies = thread::scope(|scope| {
        let threads = (0..8)
            .map(|n| {
                scope.spawn(move || {
                    let name = format!("Part{n}");
                    let payload = serde_json::json!({"format":"circt.construction.v2","top":name,
                            "modules":[{"name":name,"items":[]}]})
                    .to_string();
                    request(context, "build", payload.as_bytes())
                })
            })
            .collect::<Vec<_>>();
        threads
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(circtio_release(context), 1);
    assert_eq!(request(context, "version", b""), 0);
    for (n, id) in replies.into_iter().enumerate() {
        assert_eq!(circtio_result_status(id), 0);
        let answer: serde_json::Value = serde_json::from_slice(&result(id)).unwrap();
        assert!(answer["firrtl"]
            .as_str()
            .unwrap()
            .contains(&format!("circuit Part{n}:")));
        assert_eq!(circtio_result_status(id), -1);
    }
}

#[test]
fn errors_are_owned_diagnostics_and_do_not_poison_the_context() {
    let ctx = context();
    let data = b"\xff";
    let bad = unsafe {
        circtio_compile(
            ctx,
            CIRCTIO_FIRRTL,
            data.as_ptr(),
            data.len(),
            ptr::null(),
            0,
            0,
        )
    };
    assert_eq!(circtio_result_status(bad), 1);
    let diagnostic: serde_json::Value = serde_json::from_slice(&result(bad)).unwrap();
    assert_eq!(diagnostic["stage"], "compile");
    assert_eq!(diagnostic["severity"], "error");
    let next = request(ctx, "version", b"");
    assert_ne!(bad, next);
    assert_eq!(circtio_release(bad), 0);
    assert_eq!(result(next), b"firtool-1.162.0");
    assert_eq!(circtio_release(ctx), 1);
}
