//! Runtime ABI contract. These small providers keep the host test suite
//! independent of the sibling runtime checkout and its LLVM dependencies.
use circt_backends::{Build, Design, Event, Session, Toolchain};
use serde_json::json;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const PROVIDER: &str = r#"
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
typedef struct { uint64_t words[4]; int compiled; pthread_t owner; } Model;
#if TAG
uint32_t sim_backend_kind(void) { return KIND; }
#elif KIND == 2
int jit_sim_get_memory_idx(const Model* m, const char *name) { return -1; }
#else
int ir_sim_get_memory_idx(const Model* m, const char *name) { return -1; }
#endif
int sim_get_caps(const Model* m, uint32_t *out) { *out=KIND==3 ? 127 : 31; return 1; }
Model *sim_create(const char *data, size_t n, unsigned subcycles, char **error) {
  if(n<4 || memcmp(data,"RHDP",4)) return NULL;
  Model *m=calloc(1,sizeof(Model));
  if(m) m->owner=pthread_self();
  return m;
}
void sim_destroy(Model *m) { if (!pthread_equal(m->owner,pthread_self())) abort(); free(m); }
void sim_free_error(char *s) { free(s); }
int sim_signal(Model *m,unsigned op,const char *name,unsigned idx,uint64_t value,uint64_t *out) {
  if(!pthread_equal(m->owner,pthread_self())) return 0;
  if(op==0) { *out=!strcmp(name,"i") || !strcmp(name,"o") || !strcmp(name,"internal"); return 1; }
  if(op==6) { *out=193; return 1; }
  return 0;
}
int sim_signal_wide(Model *m,unsigned op,const char *name,unsigned idx,const uint64_t *in,uint64_t *out) {
  if(op==2) { memcpy(out,m->words,16); return 1; }
  if(op==3) { memcpy(m->words,in,16); return 1; }
  return 0;
}
int sim_poke_word_by_name(Model *m,const char *name,unsigned idx,uint64_t value) {
  if(idx>=4 || strcmp(name,"i")) return 0;
  m->words[idx]=idx==3 ? (value & 1) : value;
  return 1;
}
int sim_peek_word_by_name(Model *m,const char *name,unsigned idx,uint64_t *out) {
  if(idx>=4 || (KIND==3 && !m->compiled)) return 0;
  *out=m->words[idx];
  return 1;
}
int sim_exec(Model *m,unsigned op,uint64_t a,uint64_t b,uint64_t *out,char **error) {
  if (op==9) m->compiled=KIND==3;
  return op==0 || (op==9 && KIND==3);
}
"#;

fn provider(dir: &Path, kind: usize, tag: bool) -> PathBuf {
    let file = dir.join(format!("provider{kind}{tag}.so"));
    let c = dir.join("provider.c");
    fs::write(&c, PROVIDER).unwrap();
    let status = Command::new("cc")
        .args(["-std=c11", "-fPIC", "-pthread"])
        .arg(if cfg!(target_os = "macos") {
            "-dynamiclib"
        } else {
            "-shared"
        })
        .arg(format!("-DKIND={kind}"))
        .arg(format!("-DTAG={}", u8::from(tag)))
        .arg(c)
        .arg("-o")
        .arg(&file)
        .status()
        .unwrap();
    assert!(status.success());
    file
}

fn model(dir: &Path, backend: &str) -> PathBuf {
    let tools = Toolchain::new(env::var_os("CIRCT_HOST_BIN").expect("set CIRCT_HOST_BIN"));
    let design = Design::from_mlir(
        &tools,
        b"hw.module @Top(in %i: i193, out o: i193) { hw.output %i : i193 }",
        None,
    )
    .unwrap();
    let mut build = Build::new(backend, "native");
    build.cache = Some(dir.to_owned());
    design.build_model(&build).unwrap().directory().to_owned()
}

#[test]
fn distinguish_explicit_and_legacy_runtime_providers() {
    let tmp = tempfile::tempdir().unwrap();
    let backends = ["interpreter", "jit", "compiler"];
    let dirs = backends.map(|name| model(tmp.path(), name));
    for tag in [true, false] {
        for kind in 1..=3 {
            let library = provider(tmp.path(), kind, tag);
            for (i, backend) in backends.iter().enumerate() {
                // SAFETY: this test supplies a private ABI-compatible fixture.
                let result =
                    unsafe { Session::open(&dirs[i], "native", backend, Some(library.clone())) };
                if kind == i + 1 {
                    let sim = result.unwrap();
                    assert_eq!(sim.run(vec![Event::Peek("o".into())]).unwrap(), ["0"]);
                } else {
                    let err = result.err().expect("mismatched runtime accepted");
                    assert!(err.contains("runtime") && err.contains(backend), "{err}");
                }
            }
        }
    }
}

#[test]
fn wide_signals_are_not_truncated_even_for_internal_probes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = model(tmp.path(), "interpreter");
    let lib = provider(tmp.path(), 1, true);
    // SAFETY: this test supplies a private ABI-compatible fixture.
    let sim = unsafe { Session::open(&dir, "native", "interpreter", Some(lib)) }.unwrap();
    let high = (num_bigint::BigInt::from(1) << 192usize).to_string();
    let all = ((num_bigint::BigInt::from(1) << 193usize) - 1u32).to_string();
    let events = vec![
        Event::Poke("i".into(), json!(high)),
        Event::Evaluate,
        Event::Expect("o".into(), serde_json::from_str(&high).unwrap()),
        Event::Peek("internal".into()),
        Event::Poke("i".into(), json!(-1)),
        Event::Peek("o".into()),
        Event::Poke("i".into(), json!(3)),
        Event::Peek("o".into()),
    ];
    assert_eq!(sim.run(events).unwrap(), [high.clone(), all, "3".into()]);
    assert!(sim
        .run(vec![
            Event::Poke("i".into(), json!(high)),
            Event::Expect("o".into(), json!(0))
        ])
        .is_err());
    assert!(sim.run(vec![Event::Poke("o".into(), json!(1))]).is_err());
    assert!(sim.run(vec![Event::Peek("missing".into())]).is_err());
    std::thread::scope(|scope| {
        for value in 0..8 {
            let sim = &sim;
            scope.spawn(move || {
                let got = sim
                    .run(vec![
                        Event::Poke("i".into(), json!(value)),
                        Event::Peek("o".into()),
                    ])
                    .unwrap();
                assert_eq!(got, [value.to_string()]);
            });
        }
    });
}
