//! Build a standalone RTL model from a private projection of a verified
//! design. Only the two adapters know their tool flags and storage layout.
//! The generated library exports the same port ABI for either backend.
mod arc;
mod commands;
pub use commands::query;
mod normalize;
mod prepare;
mod steps;
mod stubs;
pub use normalize::normalize;
mod verilator;

use crate::{design::digest, Design, Port, Toolchain};
use serde_json::{Map, Value};
use std::fmt::Display;
use std::fs;
use std::path::Path;
use std::process::Command;

type Result<T> = std::result::Result<T, String>;
const PORT_ABI: &[u8] = include_bytes!("rtl/port_abi.h");

pub fn request(tools: &Toolchain, op: &str, data: Value) -> Result<Value> {
    match op {
        "rtl.export" | "rtl.export-command" | "rtl.arcilator-command" => {
            commands::request(tools, op, data)
        }
        "rtl.prepare-arc" | "rtl.prepare-arcilator" => prepare::request(tools, op, data),
        "rtl.arc-step"
        | "rtl.arc-command"
        | "rtl.control-flow"
        | "rtl.preferred-input"
        | "rtl.finalize"
        | "rtl.final-path"
        | "rtl.arc-presets" => steps::request(tools, op, data),
        "rtl.module-names" => {
            let text = data
                .get("text")
                .and_then(Value::as_str)
                .ok_or("Missing MLIR text")?;
            Ok(normalize::summary(tools, text)?.modules.into())
        }
        "rtl.arc-options" => {
            let mode = prepare::mode(data.get("cleanup_mode").and_then(Value::as_str))?;
            let steps = data
                .get("include")
                .cloned()
                .map(serde_json::from_value::<Vec<String>>)
                .transpose()
                .map_err(|e| e.to_string())?;
            let steps = prepare::include(steps.as_deref(), false)?;
            Ok(serde_json::json!({"cleanup_mode":mode,"include":steps}))
        }
        "rtl.normalize" => normalize::request(tools, data),
        // Board-specific web adapters share the generated initializer with
        // native builds, including validation of the layout-provided symbol.
        "rtl.initializer" => {
            let symbol = match data.get("symbol") {
                Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                _ => return Err("Invalid Arcilator initializer".into()),
            };
            arc::initializer(symbol).map(Value::String)
        }
        _ => Err(format!("Unsupported RTL operation {op}")),
    }
}

fn unsupported(why: impl Display) -> String {
    format!("Unsupported RTL: {why}")
}

fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
        && bytes.all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

fn validate(design: &Design, backend: &str) -> Result<()> {
    if !matches!(backend, "verilator" | "arcilator") {
        return Err(unsupported(format!("unknown backend {backend}")));
    }
    design.executable()?;
    let ports = design.interface();
    // Names are embedded in source code. Accept the common subset of
    // Verilog, C++ and LLVM symbols before generating even a declaration.
    if !identifier(design.top()) || ports.iter().any(|p| !identifier(&p.name)) {
        return Err(unsupported(format!(
            "{backend} requires portable RTL identifiers"
        )));
    }
    if ports.is_empty() || ports.iter().any(|p| !(1..=(1 << 20)).contains(&p.width)) {
        return Err(unsupported(format!(
            "{backend} port adapter accepts scalar ports of 1 to 1048576 bits"
        )));
    }
    Ok(())
}

/// Resolve every build input before consulting a cached model. Opening a
/// stored model bypasses this code entirely and requires no installed tools.
pub fn tools(design: &Design, backend: &str) -> Result<Map<String, Value>> {
    validate(design, backend)?;
    let mut tools = Map::new();
    tools.insert("bridge".into(), digest(PORT_ABI).into());
    tools.insert("builder".into(), digest(include_bytes!("rtl.rs")).into());
    let source = if backend == "verilator" {
        &include_bytes!("rtl/verilator.rs")[..]
    } else {
        &include_bytes!("rtl/arc.rs")[..]
    };
    tools.insert(
        "commands".into(),
        digest(include_bytes!("rtl/commands.rs")).into(),
    );
    tools.insert("lowering".into(), digest(source).into());
    let worker = design.tools().bin().join("circt-host");
    let bytes = fs::read(&worker).map_err(|e| format!("{}: {e}", worker.display()))?;
    tools.insert("worker".into(), digest(&bytes).into());
    let cxx = command(Command::new("c++").arg("--version"))?;
    tools.insert("cxx".into(), cxx.lines().next().unwrap_or_default().into());
    if backend == "verilator" {
        verilator::identity(&mut tools)?;
    } else {
        arc::identity(design, &mut tools)?;
    }
    Ok(tools)
}

/// Build in the caller's private staging directory. Only a successful
/// compilation produces a library for the model cache to publish.
pub fn build(design: &Design, backend: &str, work: &Path, output: &Path) -> Result<()> {
    validate(design, backend)?;
    let projected = design
        .tools()
        .host("project", design.hierarchy(), design.bytecode())?;
    if backend == "verilator" {
        verilator::build(design, work, output, &projected)
    } else {
        arc::build(design, work, output, projected)
    }
}

fn write(path: &Path, data: impl AsRef<[u8]>) -> Result<()> {
    fs::write(path, data).map_err(|e| format!("{}: {e}", path.display()))
}

fn command(cmd: &mut Command) -> Result<String> {
    let tool = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .output()
        .map_err(|e| format!("Cannot run {tool}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{tool} failed ({})\n{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn mask(port: &Port) -> u64 {
    u64::MAX >> (64 - port.width)
}

fn wrapper(work: &Path, ports: &[Port], model: &str) -> Result<()> {
    // The verified worker protocol orders inputs before outputs. sim_signal
    // relies on that prefix to reject attempts to write an output by index.
    let inputs = ports.iter().take_while(|p| p.direction == "in").count();
    if ports[inputs..].iter().any(|p| p.direction != "out") {
        return Err(unsupported("noncontiguous input ports"));
    }
    let names: Vec<_> = ports.iter().map(|p| p.name.as_str()).collect();
    let quoted = names.join("\", \"");
    let widths = ports
        .iter()
        .map(|p| p.width.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let input_csv = names[..inputs].join(",");
    let output_csv = names[inputs..].join(",");
    let source = format!(
        r#"#include <cstdint>
#include <cstring>
#include <algorithm>
static constexpr unsigned input_count = {inputs};
static constexpr unsigned port_widths[] = {{{widths}}};

// Both supported hosts store ARC and Verilator public fields in little-
// endian order. Copy the final partial word without touching adjacent state.
static inline unsigned word_bits(unsigned i, unsigned word) {{
  return std::min(64u, port_widths[i] - word * 64);
}}
static inline uint64_t read_word(const void *ptr, unsigned i, unsigned word) {{
  const unsigned n = word_bits(i, word);
  uint64_t result = 0;
  std::memcpy(&result, static_cast<const uint8_t *>(ptr) + word * 8, (n + 7) / 8);
  return result & (UINT64_MAX >> (64 - n));
}}
static inline void write_word(void *ptr, unsigned i, unsigned word, uint64_t value) {{
  const unsigned n = word_bits(i, word);
  value &= UINT64_MAX >> (64 - n);
  std::memcpy(static_cast<uint8_t *>(ptr) + word * 8, &value, (n + 7) / 8);
}}
static const char *port_names[] = {{"{quoted}"}};
static const char input_csv[] = "{input_csv}";
static const char output_csv[] = "{output_csv}";
{model}
#include "port_abi.h"
"#
    );
    write(&work.join("port_abi.h"), PORT_ABI)?;
    write(&work.join("model.cpp"), source)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn widest_port_and_identifier_boundaries() {
        let mut port = Port {
            name: "name".into(),
            direction: "in",
            ty: "i64".into(),
            width: 64,
        };
        assert_eq!(mask(&port), u64::MAX);
        port.width = 1;
        assert_eq!(mask(&port), 1);
        assert!(identifier("_foo__32"));
        for name in ["", "42", "x\0y", "x;", "x\"y", "λ"] {
            assert!(!identifier(name));
        }
    }
}
