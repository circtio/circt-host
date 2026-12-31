use crate::{ir::*, rewrite::Rewriter, Module, Result};
use std::collections::HashSet;

impl Module<'_> {
    /// Framed definition and external names, plus at most one remaining
    /// LLHD operation. Debug locations and strings never count as operations.
    pub fn hw_summary(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut reported = false;
        for module in module_ops(self.op()) {
            let name = module.name("sym_name")?;
            if name.contains('\0') {
                return Err("NUL in module symbol".into());
            }
            out.push(if module.is("hw.module") { b'D' } else { b'X' });
            out.extend(name.as_bytes());
            out.push(0);
            if !reported && has_llhd(module, &mut out) {
                reported = true;
            }
        }
        Ok(out)
    }

    /// Give the simulator's private top and ports stable, legal names.
    /// A keyword in the source language can otherwise be escaped differently
    /// by CIRCT and Verilator. Preserve the public design and its pin names.
    pub fn verilator_ports(self, args: &[String]) -> Result<Vec<u8>> {
        use crate::{string, sys::*};
        use std::mem::MaybeUninit;

        let [top, wrapper] = args else {
            return Err("Expected the selected top and a private symbol".into());
        };
        let root = definitions(self.op())
            .find(|op| op.name("sym_name").as_ref() == Ok(top))
            .ok_or_else(|| format!("Missing Verilator top {top}"))?;
        let ty = root.module_type()?;
        let rw = Rewriter::new(root, "Verilator top");
        // SAFETY: The verified HW module and its type live in this context.
        // The port getter initializes each entry. The type constructor
        // copies the array. The public ABI orders inputs before outputs,
        // even if the MLIR declaration interleaves them.
        unsafe {
            let count = hwModuleTypeGetNumInputs(ty);
            let n = count + hwModuleTypeGetNumOutputs(ty);
            let (mut input, mut output) = (0, count);
            let mut ports = Vec::new();
            for i in 0..n {
                let mut info = MaybeUninit::uninit();
                hwModuleTypeGetPort(ty, i, info.as_mut_ptr());
                let mut port = info.assume_init();
                let next = match port.dir {
                    d if d == Input => &mut input,
                    d if d == Output => &mut output,
                    _ => return Err(rw.error("Expected a unidirectional port")),
                };
                port.name = rw.string(&format!("circtioP{next}"));
                *next += 1;
                ports.push(port);
            }
            if mlirSymbolTableReplaceAllSymbolUses(string(top), string(wrapper), self.root()).value
                == 0
            {
                return Err(rw.error("Failed to rename the simulation root"));
            }
            root.set_attr("sym_name", rw.string(wrapper));
            let interface = hwModuleTypeGet(rw.ctx, n, ports.as_ptr());
            root.set_attr("module_type", mlirTypeAttrGet(interface));
        }
        self.verify("Invalid Verilator interface")?;
        Ok(self.assembly())
    }

    /// Each request owns its input. Keep only the requested HW modules and
    /// verify all symbol references before writing the response.
    pub fn project(self, names: &[String], synth: bool) -> Result<Vec<u8>> {
        let keep: HashSet<_> = names.iter().map(String::as_str).collect();
        for module in module_ops(self.op()) {
            if !keep.is_empty() && !keep.contains(module.name("sym_name")?.as_str()) {
                module.erase()?;
            } else if synth && module.is("hw.module") {
                for op in module.operations() {
                    match op.kind() {
                        "comb.divu" | "comb.divs" | "comb.modu" | "comb.mods" => lower_divider(op)?,
                        _ => {}
                    }
                }
            }
        }
        self.verify("Invalid CIRCT projection")?;
        Ok(if synth {
            self.bytecode()
        } else {
            self.assembly()
        })
    }

    pub fn export_modules(self) -> Result<Vec<u8>> {
        for definition in definitions(self.op()) {
            definition.remove_attr("sym_visibility");
        }
        self.project(&[], false)
    }
}

fn has_llhd(module: Op<'_>, out: &mut Vec<u8>) -> bool {
    for op in module.operations() {
        if op.kind().starts_with("llhd.") {
            out.push(b'L');
            out.extend(op.kind().as_bytes());
            out.push(0);
            return true;
        }
        if has_llhd(op, out) {
            return true;
        }
    }
    false
}

/// CombToSynth handles at most ten unknown input bits for division. Express
/// restoring division in Comb first so the same synthesis pass works for
/// variable operands of arbitrary width.
fn lower_divider(op: Op<'_>) -> Result<()> {
    let rw = Rewriter::new(op, "Comb divider");
    let width = integer_width(op.result().ty())
        .filter(|&w| w > 0 && w < (1 << 24) - 1)
        .ok_or_else(|| rw.error("expected a nonempty integer"))?;
    let signed = op.kind().ends_with('s');
    let modulo = op.kind().starts_with("comb.mod");
    let zero = rw.constant(width, 0)?;
    let comb = |kind, bits, args: &[_]| rw.value(kind, rw.integer(bits), args, &[]);
    let negate_if = |sign, x| {
        let negated = comb("comb.sub", width, &[zero, x])?;
        comb("comb.mux", width, &[sign, negated, x])
    };
    let (mut lhs, mut rhs) = (op.operand(0), op.operand(1));
    let mut sign = rw.extract(lhs, width - 1, 1)?;
    if signed {
        let right_sign = rw.extract(rhs, width - 1, 1)?;
        lhs = negate_if(sign, lhs)?;
        rhs = negate_if(right_sign, rhs)?;
        if !modulo {
            sign = comb("comb.xor", 1, &[sign, right_sign])?;
        }
    }

    // One extra bit records a borrow. Append a 1 to the quotient for each
    // successful subtraction, otherwise restore the previous dividend.
    let divisor = comb("comb.concat", width + 1, &[rw.constant(1, 0)?, rhs])?;
    let mut remainder = zero;
    let mut quotient = None;
    let one = rw.constant(1, 1)?;
    for i in (0..width).rev() {
        let shifted = comb(
            "comb.concat",
            width + 1,
            &[remainder, rw.extract(lhs, i, 1)?],
        )?;
        let diff = comb("comb.sub", width + 1, &[shifted, divisor])?;
        let borrow = rw.extract(diff, width, 1)?;
        remainder = comb(
            "comb.mux",
            width,
            &[
                borrow,
                rw.extract(shifted, 0, width)?,
                rw.extract(diff, 0, width)?,
            ],
        )?;
        if !modulo {
            let bit = comb("comb.xor", 1, &[borrow, one])?;
            quotient = Some(match quotient {
                None => bit,
                Some(top) => comb("comb.concat", width - i, &[top, bit])?,
            });
        }
    }
    let mut result = quotient.unwrap_or(remainder);
    if signed {
        result = negate_if(sign, result)?;
    }
    // The SDK's two-state profile defines both division and modulus by 0 as 0.
    let unit = rw.constant(width + 1, 1)?;
    let minus_one = comb("comb.sub", width + 1, &[divisor, unit])?;
    result = comb(
        "comb.mux",
        width,
        &[rw.extract(minus_one, width, 1)?, zero, result],
    )?;
    op.result().replace(result);
    op.erase()
}
