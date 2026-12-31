//! The pinned Verilog frontend may omit an ANSI output variable's
//! initializer before the first Moore pass. Only diagnose concrete evidence
//! at a typed declaration's own source location. Never evaluate or rewrite
//! source text, or open a file selected by an MLIR location.
use crate::{bytes, ir::*, sys::*, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub(super) struct Declarations {
    file: PathBuf,
    source: Vec<u8>,
    lines: Vec<usize>,
}

impl Declarations {
    pub(super) fn read(path: &str) -> Option<Self> {
        let file = fs::canonicalize(path).ok()?;
        if !file.is_file() {
            return None;
        }
        let source = fs::read(&file).ok()?;
        let mut lines = vec![0];
        lines.extend(
            source
                .iter()
                .enumerate()
                .filter_map(|(i, c)| (*c == b'\n').then_some(i + 1)),
        );
        Some(Self {
            file,
            source,
            lines,
        })
    }

    pub(super) fn check(&self, module: Op<'_>) -> Result<()> {
        let ty = module.module_type()?;
        // SAFETY: verified module type, with the strings borrowed only while
        // this operation and its owning MLIR context remain alive.
        let outputs: std::collections::HashSet<_> = unsafe {
            (0..hwModuleTypeGetNumOutputs(ty))
                .map(|i| bytes(hwModuleTypeGetOutputName(ty, i)))
                .collect()
        };
        for var in module
            .operations()
            .filter(|op| op.is("moore.variable") && op.operand_count() == 0)
        {
            let Some(name) = var.attr("name").map(attribute) else {
                continue;
            };
            if !outputs.contains(name.as_slice()) {
                continue;
            }
            let loc = var.loc();
            // SAFETY: reject names, fused locations and macro call sites.
            // A direct file/line/column is required for this diagnostic.
            let (path, line, column) = unsafe {
                if !mlirLocationIsAFileLineColRange(loc) {
                    continue;
                }
                (
                    identifier(mlirLocationFileLineColRangeGetFilename(loc)),
                    mlirLocationFileLineColRangeGetStartLine(loc) as usize,
                    mlirLocationFileLineColRangeGetStartColumn(loc) as usize,
                )
            };
            let Ok(path) = std::str::from_utf8(&path) else {
                continue;
            };
            if line == 0 || column == 0 || !same_file(path, &self.file) {
                continue;
            }
            let Some(&start) = self.lines.get(line - 1) else {
                continue;
            };
            let Some(tail) = self.source.get(start + column - 1..) else {
                continue;
            };
            if assigned(tail, &name) {
                let name = String::from_utf8_lossy(&name);
                return Err(format!("{path}:{line}:{column}: CIRCT omitted the initializer on output port '{name}'. Use an explicit initial block or import the Verilog from source."));
            }
        }
        Ok(())
    }
}

fn same_file(path: &str, file: &Path) -> bool {
    Path::new(path) == file || fs::canonicalize(path).is_ok_and(|candidate| candidate == file)
}

// Look for just the assignment token after this port name. An initializer
// on a neighboring declaration, comments and equality operators do not count.
fn assigned(source: &[u8], name: &[u8]) -> bool {
    if name.is_empty()
        || !name
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
    {
        return false;
    }
    let Some(mut tail) = source.strip_prefix(name) else {
        return false;
    };
    loop {
        tail = tail.trim_ascii_start();
        if let Some(rest) = tail.strip_prefix(b"//") {
            let Some(end) = rest.iter().position(|b| *b == b'\n') else {
                return false;
            };
            tail = &rest[end + 1..];
        } else if let Some(rest) = tail.strip_prefix(b"/*") {
            let Some(end) = rest.windows(2).position(|pair| pair == b"*/") else {
                return false;
            };
            tail = &rest[end + 2..];
        } else {
            return tail.starts_with(b"=") && !tail.starts_with(b"==") && !tail.starts_with(b"=>");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_only_the_named_port_token() {
        assert!(assigned(b"q='1);", b"q"));
        assert!(assigned(b"q /*ignored*/ // more\n = RESET);", b"q"));
        for bytes in [
            &b"q, p = '1"[..],
            b"q2='1",
            b"q /* = 0 */ )",
            b"q // = 1\n)",
            b"q==1",
            b"q<=1",
        ] {
            assert!(!assigned(bytes, b"q"));
        }
    }
}
