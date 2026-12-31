//! Private RTL rewrites for Arcilator and constant register initialization.
use crate::{bytes, ir::*, rewrite::Rewriter, string, sys::*, Module, Result};
use std::collections::HashMap;

impl Module<'_> {
    pub fn tap_ports(self, args: &[String]) -> Result<Vec<u8>> {
        let (top, requests) = args
            .split_first()
            .filter(|(_, rest)| rest.len() % 2 == 0)
            .ok_or("Expected a top and path/width pairs")?;
        let modules = definitions(self.op())
            .map(|op| Ok((op.name("sym_name")?, op)))
            .collect::<Result<HashMap<_, _>>>()?;
        let root = *modules
            .get(top)
            .ok_or_else(|| format!("Unknown probe root {top}"))?;
        for request in requests.chunks(2) {
            let path = &request[0];
            let invalid = || format!("Invalid probe port or width {path}");
            let width = request[1].parse::<u32>().map_err(|_| invalid())?;
            let mut parts = path.split('/');
            let port = parts.next_back().ok_or_else(invalid)?;
            let mut module = root;
            for name in parts {
                module = module
                    .operations()
                    .find(|op| {
                        op.is("hw.instance") && op.name("instanceName").as_deref() == Ok(name)
                    })
                    .and_then(|op| modules.get(&op.name("moduleName").ok()?).copied())
                    .ok_or_else(|| format!("Unknown instance in probe {path}"))?;
            }
            let ty = module.module_type()?;
            let block = module.body().ok_or_else(invalid)?;
            let output = block.terminator()?;
            // A verified HW module pairs arguments with input ports and
            // terminator operands with output ports in declaration order.
            let mut value = unsafe {
                (0..hwModuleTypeGetNumOutputs(ty))
                    .find(|&i| bytes(hwModuleTypeGetOutputName(ty, i)) == port.as_bytes())
                    .map(|i| output.operand(i as usize))
                    .or_else(|| {
                        (0..hwModuleTypeGetNumInputs(ty))
                            .find(|&i| bytes(hwModuleTypeGetInputName(ty, i)) == port.as_bytes())
                            .and_then(|i| block.args().nth(i as usize))
                    })
            }
            .ok_or_else(invalid)?;
            let rw = Rewriter::new(output, path);
            let bits = integer_width(value.ty())
                .filter(|&w| width > 0 && w >= width)
                .ok_or_else(|| rw.error("incompatible port width"))?;
            if width < bits {
                value = rw.extract(value, 0, width)?;
            }
            rw.create(
                "arc.tap",
                None,
                &[value],
                &[("names", rw.array(&[rw.string(port)]))],
            )?;
        }
        self.project(&[], false)
    }

    pub fn arc_presets(self) -> Result<Vec<u8>> {
        self.prepare_presets(true)
    }

    // CIRCT 1.162 spills the aggregate initializer to a wire. Reading that
    // wire in a declaration can sample Z before continuous assignments run.
    // Pack only the storage on this private export copy, keeping clock levels.
    pub fn verilog_presets(self) -> Result<Vec<u8>> {
        self.prepare_presets(false)
    }

    fn prepare_presets(self, arc: bool) -> Result<Vec<u8>> {
        let mut changed = false;
        let mut registers = vec![];
        for op in definitions(self.op()).flat_map(Op::operations) {
            match op.kind() {
                "seq.const_clock" if arc => changed |= suppress_startup_edge(op)?,
                "seq.firreg"
                    if op.attr("preset").is_some()
                        && unsafe { hwTypeIsAArrayType(op.result().ty()) } =>
                {
                    registers.push(op)
                }
                _ => {}
            }
        }
        if registers.is_empty() && !changed {
            // The caller uses an empty response to reuse the original artifact.
            return Ok(Vec::new());
        }
        for reg in registers {
            pack_register(reg)?;
        }
        self.project(&[], false)
    }
}

// ARC starts clock histories low. A tied-high clock would create a false
// startup edge. Ignore it only on event operands, preserving all data uses.
fn suppress_startup_edge(op: Op<'_>) -> Result<bool> {
    let rw = Rewriter::new(op, "Arcilator state initialization");
    let low = unsafe {
        mlirAttributeParseGet(
            rw.ctx,
            string(c"#seq<clock_constant low> : !seq.clock".to_bytes()),
        )
    };
    if low.ptr.is_null() {
        return Err(rw.error("cannot construct constant clock"));
    }
    if op.require("value")? == low {
        return Ok(false);
    }
    let clock = op.result();
    let mut idle = None;
    for user in clock.users() {
        let index = match user.kind() {
            "seq.firreg" | "seq.compreg" | "seq.compreg.ce" => 1,
            "seq.firmem.read_port" | "seq.firmem.write_port" | "seq.firmem.read_write_port" => 2,
            _ => continue,
        };
        if user.operands().nth(index) == Some(clock) {
            let value = match idle {
                Some(value) => value,
                None => rw.value("seq.const_clock", clock.ty(), &[], &[("value", low)])?,
            };
            idle = Some(value);
            user.set_operand(index, value);
        }
    }
    Ok(idle.is_some())
}

// ARC lowers presets via hw.constant, so its internal register storage must
// be an integer. Cloning preserves the symbol, debug info, and reset kind.
fn pack_register(reg: Op<'_>) -> Result<()> {
    let rw = Rewriter::new(reg, "Packed register initialization");
    let array = reg.result().ty();
    let bits = unsafe { hwGetBitWidth(array) };
    if !(1..1 << 24).contains(&bits) {
        return Err(rw.error("expected packed storage with a known width"));
    }
    if !matches!(reg.operand_count(), 2 | 4) {
        return Err(rw.error("unexpected seq.firreg operands"));
    }
    let word = rw.integer(bits as u32);
    let data = rw.value("hw.bitcast", word, &[reg.operand(0)], &[])?;
    let reset = if reg.operand_count() == 4 {
        Some(rw.value("hw.bitcast", word, &[reg.operand(3)], &[])?)
    } else {
        None
    };
    // SAFETY: The clone has the same verified arity as reg, and is detached
    // until all operand and result types agree. The block takes ownership.
    let packed = unsafe {
        let packed = Op::wrap(mlirOperationClone(reg.0));
        packed.set_operand(0, data);
        if let Some(reset) = reset {
            packed.set_operand(3, reset);
        }
        mlirValueSetType(packed.result().0, word);
        mlirBlockInsertOwnedOperationBefore(reg.block().0, reg.0, packed.0);
        packed
    };
    let unpacked = rw.value("hw.bitcast", array, &[packed.result()], &[])?;
    reg.result().replace(unpacked);
    reg.erase()
}
