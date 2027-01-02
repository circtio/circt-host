//! Include the exact backend sources in the cache identity, including the
//! Cargo lock and worker dependencies, without embedding working tree paths.
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

fn visit(p: &Path, h: &mut Sha256) {
    if p.is_dir() {
        let mut files = fs::read_dir(p)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        files.sort();
        for file in files {
            // Match the source gem. Ignore dotfiles, local caches and editor
            // backups even when rebuilding directly in a developer checkout.
            if file.file_name().unwrap().to_string_lossy().starts_with('.') {
                continue;
            }
            if file.is_dir()
                || matches!(
                    file.extension().and_then(|ext| ext.to_str()),
                    Some("rs" | "h" | "inc" | "txt" | "cpp" | "in")
                )
            {
                visit(&file, h)
            }
        }
    } else if p.is_file() {
        let bytes = fs::read(p).unwrap();
        h.update(p.to_string_lossy().as_bytes());
        h.update([0]);
        h.update(Sha256::digest(&bytes));
    }
}
fn main() {
    println!(
        "cargo:rustc-env=CIRCTIO_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    let mut digest = Sha256::new();
    for path in [
        "../../Cargo.lock",
        "../../Cargo.toml",
        "build.rs",
        "Cargo.toml",
        "src",
        "../circt-builder/Cargo.toml",
        "../circt-builder/src",
        "../circt-projection/Cargo.toml",
        "../circt-projection/src",
        "../circt-sys/Cargo.toml",
        "../circt-sys/build.rs",
        "../circt-sys/wrapper.h",
        "../circt-mlir/Cargo.toml",
        "../circt-worker/Cargo.toml",
        "../circt-worker/build.rs",
        "../circt-sys/src",
        "../circt-mlir/src",
        "../circt-worker/src",
    ] {
        println!("cargo:rerun-if-changed={path}");
        visit(Path::new(path), &mut digest);
    }
    println!("cargo:rustc-env=CIRCTIO_LOWERING={:x}", digest.finalize());
}
