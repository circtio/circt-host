use circt_backends::{Build, Design, Model, Toolchain};
use std::{env, fs};
fn plus() -> Design {
    let tools = Toolchain::new(env::var_os("CIRCT_HOST_BIN").unwrap());
    Design::from_mlir(
        &tools,
        br#"hw.module @Plus(in %d: i8, out q: i8){
        %k = hw.constant 1 : i8
        %s = comb.add %d, %k : i8 loc("chip.sv":3:4)
        hw.output %s : i8
    }"#,
        None,
    )
    .unwrap()
}
#[test]
fn immutable_cache_validates_bytes_and_source_maps() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = Build::new("interpreter", "native");
    b.cache = Some(dir.path().into());
    b.debug = true;
    let d = plus();
    let first = d.build_model(&b).unwrap();
    let saved = Model::load(first.directory(), "native", Some("interpreter"), None).unwrap();
    assert_eq!(saved.manifest["ports"][0]["name"], "d");
    assert_eq!(saved.manifest["capabilities"][0], "internal_probes");
    assert_eq!(saved.manifest["model_id"], first.manifest["model_id"]);
    assert!(Model::load(first.directory(), "foreign", None, None).is_err());
    assert!(Model::load(first.directory(), "native", Some("verilator"), None).is_err());
    fs::write(first.directory().join("sources.json"), b"{}").unwrap();
    assert!(d.build_model(&b).unwrap_err().contains("Source map digest"));
    b.debug = false;
    let base = d.build_model(&b).unwrap();
    assert_ne!(base.directory(), first.directory());
    fs::write(&base.path, b"bad").unwrap();
    assert!(d.build_model(&b).unwrap_err().contains("Model digest"));
}
#[test]
fn rejects_unknown_options_and_wrong_abi() {
    let mut b = Build::new("interpreter", "native");
    let d = plus();
    b.options.insert("skip_verification".into(), true.into());
    assert!(d.build_model(&b).is_err());
    let b = Build::new("jit", "wasm32-unknown-unknown");
    assert!(d.build_model(&b).is_err());
}

/// Vendored browser models must agree across checkouts, profiles and host
/// platforms. A loader shim changes the executable bytes, not its semantics.
#[test]
fn web_plan_survives_worker_repackaging_but_native_cache_is_local() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let entry = root.path().join("circt-host");
    let real = std::path::PathBuf::from(env::var_os("CIRCT_HOST_BIN").unwrap());
    std::os::unix::fs::symlink(real.join("circt-host"), root.path().join("real-host")).unwrap();
    fs::write(
        &entry,
        "#!/bin/sh\nexec \"$(dirname \"$0\")/real-host\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
    let original = plus();
    let moved = Design::from_mlir(&Toolchain::new(root.path()), original.mlir(), None).unwrap();
    assert_eq!(original.fingerprint(), moved.fingerprint());
    for target in ["native", "wasm32-unknown-unknown"] {
        let mut build = Build::new("compiler", target);
        build.cache = Some(root.path().join("first"));
        let a = original.build_model(&build).unwrap();
        build.cache = Some(root.path().join("second"));
        let b = moved.build_model(&build).unwrap();
        if target == "native" {
            assert_ne!(a.manifest["model_id"], b.manifest["model_id"]);
        } else {
            assert_eq!(a.manifest["model_id"], b.manifest["model_id"]);
            assert_eq!(fs::read(a.path).unwrap(), fs::read(b.path).unwrap());
        }
    }
}

#[test]
fn standalone_rtl_cannot_be_labeled_as_cross_compiled() {
    let d = plus();
    let dir = tempfile::tempdir().unwrap();
    for backend in ["arcilator", "verilator"] {
        // A source-generated Rust plan may be portable. A shared
        // library built with the host C++ toolchain cannot be retargeted.
        let mut build = Build::new(backend, "other-cpu-linux");
        build.cache = Some(dir.path().into());
        let err = d.build_model(&build).unwrap_err();
        assert!(err.contains("cannot cross-compile"), "{err}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[test]
fn custom_backend_publishes_once_per_file_and_discards_failed_builds() {
    use circt_backends::{Backend, Recipe};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Custom<'a> {
        file: &'a str,
        builds: AtomicUsize,
    }
    impl Backend for Custom<'_> {
        fn recipe(&self, _: &Design, _: &Build) -> Result<Recipe, String> {
            Ok(Recipe {
                file: self.file.into(),
                tools: Default::default(),
                options: Default::default(),
                capabilities: Vec::new(),
            })
        }
        fn compile(
            &self,
            _: &Design,
            _: &Build,
            _: &Path,
            out: &Path,
            _: &str,
        ) -> Result<(), String> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            fs::write(out, self.file).map_err(|e| e.to_string())?;
            if self.file == "partial.bin" {
                return Err("backend interrupted".into());
            }
            Ok(())
        }
    }

    let root = tempfile::tempdir().unwrap();
    let mut build = Build::new("custom", "native");
    build.cache = Some(root.path().to_owned());
    let design = plus();
    let mut backend = Custom {
        file: "model.bin",
        builds: AtomicUsize::new(0),
    };
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let model = design.build_with(&build, &backend).unwrap();
                assert_eq!(fs::read(&model.path).unwrap(), b"model.bin");
            });
        }
    });
    assert_eq!(backend.builds.load(Ordering::SeqCst), 1);
    backend.file = "updated.bin";
    let next = design.build_with(&build, &backend).unwrap();
    assert!(next.path.ends_with("updated.bin"));
    assert_eq!(fs::read(next.path).unwrap(), b"updated.bin");
    for name in ["manifest.json", "sources.json", "../invalid", "", ".hidden"] {
        backend.file = name;
        assert_eq!(
            design.build_with(&build, &backend).unwrap_err(),
            "Invalid model file"
        );
    }
    assert_eq!(backend.builds.load(Ordering::SeqCst), 2);
    backend.file = "partial.bin";
    assert_eq!(
        design.build_with(&build, &backend).unwrap_err(),
        "backend interrupted"
    );
    let dirs = fs::read_dir(root.path())
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().is_dir())
        .count();
    assert_eq!(dirs, 2);
}
