use super::{
    command, identifier, mask, unsupported, wrapper, write, Design, Map, Result, Toolchain, Value,
};
use circt_builder::{Expr, ResetKind};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) const FLATTEN: &str =
    "builtin.module(hw-flatten-modules{hw-inline-public hw-inline-with-state})";

struct ObjectCompiler {
    name: &'static str,
    program: PathBuf,
    flags: &'static [&'static str],
}

impl ObjectCompiler {
    fn native(arc: &Path) -> Result<Self> {
        Self::for_target(arc, std::env::consts::OS, std::env::consts::ARCH)
    }

    fn for_target(arc: &Path, os: &str, arch: &str) -> Result<Self> {
        // The macOS release's llc only contains the X86 backend. Arcilator
        // can run via Rosetta, but the client loads an arm64 shared object.
        if (os, arch) == ("macos", "aarch64") {
            return Ok(Self {
                name: "clang",
                program: "/usr/bin/clang".into(),
                flags: &[
                    "-target",
                    "arm64-apple-macosx15.0",
                    "-Wno-override-module",
                    "-c",
                    "-fPIC",
                    "-O2",
                ],
            });
        }

        // Prefer LLVM from the same release as the IR producer.
        let sibling = fs::canonicalize(arc)
            .map_err(|e| e.to_string())?
            .with_file_name("llc");
        Ok(Self {
            name: "llc",
            program: if sibling.is_file() {
                sibling
            } else {
                Toolchain::find("llc")?
            },
            flags: &["-filetype=obj", "-O2", "-relocation-model=pic"],
        })
    }
}

pub(super) fn identity(design: &Design, tools: &mut Map<String, Value>) -> Result<()> {
    let arc = Toolchain::tool("arcilator")?;
    tools.insert(
        "arcilator".into(),
        command(Command::new(&arc).arg("--version"))?.into(),
    );
    let compiler = ObjectCompiler::native(&arc)?;
    let version = command(Command::new(compiler.program).arg("--version"))?;
    tools.insert(
        compiler.name.into(),
        version
            .lines()
            .take(4)
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
    );
    if design.hierarchy().len() > 1 {
        tools.insert("flatten".into(), FLATTEN.into());
        let opt = Toolchain::tool("circt-opt")?;
        tools.insert(
            "circt_opt".into(),
            command(Command::new(opt).arg("--version"))?.into(),
        );
    }
    Ok(())
}

// This function name comes from the state layout. Never interpolate a
// string from that file until it has passed the same checks as a port name.
pub(super) fn initializer(symbol: Option<&str>) -> Result<String> {
    let Some(name) = symbol.filter(|name| !name.is_empty()) else {
        return Ok("static inline void rhdl_arc_initialize(void *state) { (void)state; }".into());
    };
    if !identifier(name) {
        return Err(format!("Invalid Arcilator initializer {name:?}"));
    }
    Ok(format!(
        r#"#ifdef __cplusplus
extern "C"
#endif
void {name}(void *);
static inline void rhdl_arc_initialize(void *state) {{ {name}(state); }}
"#
    ))
}

// ARC can model an asynchronous clear by clocking an isolated reset domain
// while asserted and restoring the original physical level. Never advance
// unrelated registers, memory ports, or gated clocks in this sequence.
fn async_reset(design: &Design) -> Result<Option<String>> {
    let asynchronous = design.hierarchy().iter().any(|name| {
        design.definitions()[name]
            .operations
            .iter()
            .any(|op| op.attributes.contains_key("isAsync"))
    });
    if !asynchronous {
        return Ok(None);
    }
    let invalid = || unsupported("Arcilator requires a single isolated asynchronous reset domain");
    let model = design.flat("")?;
    if !model.memories.is_empty() {
        return Err(invalid());
    }
    // A child input has its own physical name. Follow only single-bit
    // identity assignments to top ports. Logic in either path is a gate,
    // even if optimization would normally simplify it away.
    let aliases: HashMap<_, _> = model
        .assigns
        .iter()
        .filter_map(|a| match &model.exprs[a.expr] {
            Expr::Signal(1, source) => Some((a.target.as_str(), source.as_str())),
            _ => None,
        })
        .collect();
    let inputs: HashMap<_, _> = design
        .interface()
        .iter()
        .enumerate()
        .filter(|(_, port)| port.direction == "in" && port.width == 1)
        .map(|(i, port)| (port.name.as_str(), i))
        .collect();
    let input = |name: Option<&str>| {
        let mut current = name.ok_or_else(invalid)?;
        for _ in 0..=aliases.len() {
            if let Some(&index) = inputs.get(current) {
                return Ok(index);
            }
            current = aliases.get(current).ok_or_else(invalid)?;
        }
        Err(invalid())
    };
    let mut domain = None;
    for process in &model.processes {
        let clock = input(process.clock.as_deref())?;
        let reset = input(process.reset.as_deref())?;
        let next = (clock, reset, u8::from(!process.reset_active_low));
        if process.reset_kind != ResetKind::Async
            || clock == reset
            || domain.is_some_and(|prior| prior != next)
        {
            return Err(invalid());
        }
        domain = Some(next);
    }
    let (clk, rst, active) = domain.ok_or_else(invalid)?;
    let top = design.top();
    Ok(Some(format!(
        r#"if (read({rst}) == {active}) {{
      const auto level = read({clk});
      write({clk}, 0);
      {top}_eval(bytes);
      write({clk}, 1);
      {top}_eval(bytes);
      write({clk}, level);
    }}"#
    )))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Layout {
    name: String,
    num_state_bytes: usize,
    initial_fn_sym: Option<String>,
    states: Vec<State>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    name: String,
    offset: usize,
    num_bits: u32,
    #[serde(rename = "type")]
    kind: String,
}

fn model(design: &Design, layout: Layout, reset: &str) -> Result<String> {
    let init = initializer(layout.initial_fn_sym.as_deref())?;
    let size = layout.num_state_bytes;
    let mut ports = HashMap::new();
    for state in &layout.states {
        if matches!(state.kind.as_str(), "input" | "output")
            && ports.insert(&state.name, state).is_some()
        {
            return Err(unsupported(format!("Duplicate ARC port {}", state.name)));
        }
    }
    let mut reads = String::new();
    let mut writes = String::new();
    for (i, port) in design.interface().iter().enumerate() {
        let state = ports
            .get(&port.name)
            .ok_or_else(|| unsupported(format!("Missing ARC port {}", port.name)))?;
        let input = port.direction == "in";
        if state.num_bits != port.width || (state.kind == "input") != input {
            return Err(unsupported(format!("Incompatible ARC port {}", port.name)));
        }
        let offset = state.offset;
        let len = port.width.div_ceil(8) as usize;
        if offset.checked_add(len).is_none_or(|end| end > size) {
            return Err(unsupported("ARC state offset out of bounds"));
        }
        let mask = mask(port);
        writeln!(reads, "      case {i}: std::memcpy(&value, bytes + {offset}, {len}); return value & {mask}ULL;").unwrap();
        if input {
            writeln!(writes, "      case {i}: value &= {mask}ULL; std::memcpy(bytes + {offset}, &value, {len}); return;").unwrap();
        }
    }
    let top = design.top();
    Ok(format!(
        r#"extern "C" void {top}_eval(void *);
{init}
struct Model {{
  alignas(64) uint8_t bytes[{size}] = {{}};
  Model() {{ rhdl_arc_initialize(bytes); }}
  void eval() {{
    {reset}
    {top}_eval(bytes);
  }}
  uint64_t read(unsigned i) {{
    uint64_t value = 0;
    switch (i) {{
{reads}      default: return 0;
    }}
  }}
  void write(unsigned i, uint64_t value) {{
    switch (i) {{
{writes}      default: return;
    }}
  }}
}};"#
    ))
}

pub(super) fn input(design: &Design, projected: Vec<u8>) -> Result<Vec<u8>> {
    let tools = design.tools();
    let packed = tools.host("arc-presets", &[] as &[&str], &projected)?;
    let input = if packed.is_empty() { projected } else { packed };
    // Arcilator emits one evaluation function per public definition.
    // Flatten the private copy so the top owns every child's logic and state.
    if design.hierarchy().len() > 1 {
        tools.opt(&input, &[&format!("--pass-pipeline={FLATTEN}")])
    } else {
        Ok(input)
    }
}

pub(super) fn build(design: &Design, work: &Path, output: &Path, projected: Vec<u8>) -> Result<()> {
    let reset = async_reset(design)?;
    write(&work.join("design.mlir"), input(design, projected)?)?;
    let arc = Toolchain::tool("arcilator")?;
    let mut extra = Vec::new();
    if reset.is_some() {
        extra.push("--async-resets-as-sync".into());
    }
    let args = super::commands::arcilator("design.mlir", "state.json", "model.ll", &extra);
    command(Command::new(&arc).current_dir(work).args(&args[1..]))?;
    let raw = fs::read(work.join("state.json")).map_err(|e| format!("Reading ARC state: {e}"))?;
    let layouts: Vec<Layout> =
        serde_json::from_slice(&raw).map_err(|e| format!("Invalid ARC state: {e}"))?;
    let layout = layouts
        .into_iter()
        .find(|entry| entry.name == design.top())
        .ok_or_else(|| unsupported(format!("Missing ARC state for {}", design.top())))?;
    let body = model(design, layout, reset.as_deref().unwrap_or_default())?;
    wrapper(work, design.interface(), &body)?;
    let compiler = ObjectCompiler::native(&arc)?;
    command(
        Command::new(compiler.program)
            .current_dir(work)
            .args(compiler.flags)
            .args(["model.ll", "-o", "model.o"]),
    )?;
    command(
        Command::new("c++")
            .args(["-std=c++17", "-fPIC", "-O2", "-shared"])
            .arg(work.join("model.cpp"))
            .arg(work.join("model.o"))
            .arg("-o")
            .arg(output),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_silicon_compiles_ir_with_the_native_xcode_driver() {
        let compiler = ObjectCompiler::for_target(Path::new("unused"), "macos", "aarch64").unwrap();
        assert_eq!(compiler.name, "clang");
        assert_eq!(compiler.program, Path::new("/usr/bin/clang"));
        assert_eq!(
            compiler.flags,
            [
                "-target",
                "arm64-apple-macosx15.0",
                "-Wno-override-module",
                "-c",
                "-fPIC",
                "-O2",
            ]
        );
    }

    #[test]
    fn linux_and_intel_macos_prefer_the_pinned_llc() {
        let dir = tempfile::tempdir().unwrap();
        let arc = dir.path().join("arcilator");
        let llc = dir.path().join("llc");
        fs::write(&arc, "").unwrap();
        fs::write(&llc, "").unwrap();
        for os in ["linux", "macos"] {
            let compiler = ObjectCompiler::for_target(&arc, os, "x86_64").unwrap();
            assert_eq!(compiler.name, "llc");
            assert_eq!(compiler.program, llc.canonicalize().unwrap());
            assert_eq!(
                compiler.flags,
                ["-filetype=obj", "-O2", "-relocation-model=pic"]
            );
        }
    }
}
