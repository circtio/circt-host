use super::{command, mask, wrapper, write, Design, Map, Result, Toolchain, Value};
use std::fmt::Write;
use std::fs;
use std::path::Path;
use std::process::Command;

const VERSION: &str = "5.048";
fn header_version(header: &str) -> Option<&str> {
    header.lines().find_map(|line| {
        let mut tokens = line.split_whitespace();
        if tokens.next()? != "#define" || tokens.next()? != "VERILATOR_VERSION" {
            return None;
        }
        Some(tokens.next()?.strip_prefix('"')?.trim_end_matches('"'))
    })
}

fn installation() -> Result<(String, String)> {
    let banner = command(Command::new("verilator").arg("--version"))?;
    if !banner.split_whitespace().take(2).eq(["Verilator", VERSION]) {
        return Err(format!("Expected Verilator {VERSION}, found {banner}. Install the pinned release and check PATH."));
    }
    let root = command(Command::new("verilator").args(["--getenv", "VERILATOR_ROOT"]))?;
    let path = Path::new(&root).join("include/verilated_config.h");
    let header = fs::read_to_string(&path).map_err(|e| {
        format!(
            "Expected Verilator {VERSION} headers at {}: {e}",
            path.display()
        )
    })?;
    let version = header_version(&header).unwrap_or("no version");
    if version != VERSION {
        return Err(format!(
            "Expected Verilator {VERSION} headers, {} reports {version}. Check VERILATOR_ROOT.",
            path.display()
        ));
    }
    Ok((banner, root))
}

pub(super) fn identity(tools: &mut Map<String, Value>) -> Result<()> {
    let firtool = Toolchain::tool("firtool")?;
    tools.insert(
        "firtool".into(),
        command(Command::new(firtool).arg("--version"))?.into(),
    );
    let (banner, root) = installation()?;
    tools.insert("verilator".into(), banner.into());
    tools.insert("verilator_root".into(), root.into());
    Ok(())
}

pub(super) fn build(design: &Design, work: &Path, output: &Path, projected: &[u8]) -> Result<()> {
    installation()?;
    let mut top = "CirctioSimTop".to_string();
    while design.hierarchy().contains(&top) {
        top.push('X');
    }
    let renamed =
        design
            .tools()
            .host("verilator-ports", &[design.top(), top.as_str()], projected)?;
    let sv = super::commands::verilog(design.tools(), &renamed, &[])?;
    write(&work.join("model.sv"), sv)?;
    let mut reads = String::new();
    let mut writes = String::new();
    for (i, port) in design.interface().iter().enumerate() {
        let field = format!("circtioP{i}");
        if port.width > 64 {
            writeln!(
                reads,
                "      case {i}: return read_word(dut.{field}.data(), i, word);"
            )
            .unwrap();
            if port.direction == "in" {
                writeln!(
                    writes,
                    "      case {i}: write_word(dut.{field}.data(), i, word, value); return;"
                )
                .unwrap();
            }
            continue;
        }
        writeln!(reads, "      case {i}: return dut.{field};").unwrap();
        if port.direction == "in" {
            writeln!(
                writes,
                "      case {i}: dut.{field} = value & {}ULL; return;",
                mask(port)
            )
            .unwrap();
        }
    }
    wrapper(
        work,
        design.interface(),
        &format!(
            r#"#include "VRhdl.h"
struct Model {{
  VerilatedContext context;
  VRhdl dut{{&context}};
  ~Model() {{ dut.final(); }}
  void eval() {{ dut.eval(); }}
  uint64_t read(unsigned i, unsigned word = 0) {{
    switch (i) {{
{reads}      default: return 0;
    }}
  }}
  void write(unsigned i, uint64_t value, unsigned word = 0) {{
    switch (i) {{
{writes}      default: return;
    }}
  }}
}};"#
        ),
    )?;

    // Verilator delegates the link to make. Only fixed relative filenames
    // enter that makefile, even if the caller's cache path has spaces.
    command(Command::new("verilator").current_dir(work).args([
        "--cc",
        "--exe",
        "--build",
        "--top-module",
        &top,
        "--prefix",
        "VRhdl",
        "--Mdir",
        "objects",
        "-Wno-fatal",
        "--x-initial",
        "0",
        "--x-assign",
        "0",
        "-CFLAGS",
        "-fPIC",
        "-LDFLAGS",
        "-shared",
        "-o",
        "compiled.so",
        "model.sv",
        "model.cpp",
    ]))?;
    fs::copy(work.join("objects/compiled.so"), output)
        .map_err(|e| format!("Installing Verilator model at {}: {e}", output.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_runtime_headers_independently_of_the_binary() {
        assert_eq!(
            header_version("#define VERILATOR_VERSION \"5.048 2026-04-26\""),
            Some(VERSION)
        );
        assert_eq!(
            header_version("#define  VERILATOR_VERSION \"5.048-devel\""),
            Some("5.048-devel")
        );
        assert_eq!(
            header_version("#define VERILATOR_VERSION_INTEGER 5048000"),
            None
        );
    }
}
