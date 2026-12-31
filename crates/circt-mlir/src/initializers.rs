//! Carry explicit Verilog startup values across MooreToCore and Deseq.
//! A one-shot assignment initializes state. It does not add another driver.
use crate::{ir::*, rewrite::Rewriter, string, sys::*, Module, Result};
use std::collections::HashSet;
mod ports;

const INITIAL: &str = "rhdl.initial";

impl Module<'_> {
    pub fn materialize_initializers(self) -> Result<Vec<u8>> {
        self.materialize_initializers_in(None)
    }

    pub fn materialize_initializers_in(mut self, source: Option<&str>) -> Result<Vec<u8>> {
        let declarations = source.and_then(ports::Declarations::read);
        let mut initialized = false;
        for module in self.op().operations().filter(|op| op.is("moore.module")) {
            if let Some(decls) = &declarations {
                decls.check(module)?;
            }
            for proc in module.operations().filter(|op| op.is("moore.procedure")) {
                collect_writes(proc)?;
            }
            // MooreToCore also creates zeroes for uninitialized variables.
            // Use a temporary location tag to follow explicit values only.
            for var in module.operations().filter(|op| op.is("moore.variable")) {
                if var.operand_count() == 1 && var.operand(0).is("moore.constant") {
                    initialized = true;
                    var.set_loc(unsafe {
                        mlirLocationNameGet(var.context(), string(INITIAL), var.loc())
                    });
                }
            }
        }
        if !initialized {
            return Ok(Vec::new()); // Keep input on the regular circt-verilog path.
        }
        self.moore_to_core()?;
        self.visit_signals(mark)
    }

    pub fn attach_presets(self) -> Result<Vec<u8>> {
        self.visit_signals(attach)
    }

    fn visit_signals(self, visit: fn(Op<'_>) -> Result<()>) -> Result<Vec<u8>> {
        for op in definitions(self.op())
            .flat_map(Op::operations)
            .filter(|op| op.is("llhd.sig"))
        {
            visit(op)?;
        }
        self.verify(
            &Rewriter::new(self.op(), "Verilog initialization").error("invalid LLHD module"),
        )?;
        Ok(self.bytecode())
    }
}

fn collect_writes(proc: Op<'_>) -> Result<()> {
    // Only whole, untimed initial blocks of direct constant assignments.
    // Leave control flow, part selects and memory writes for CIRCT.
    if uint(proc.require("kind")?)? != 0 || proc.blocks().count() != 1 {
        return Ok(());
    }
    let mut writes = vec![];
    for op in proc.operations() {
        if op.is("moore.return") {
            continue;
        }
        if !op.is("moore.blocking_assign")
            || !op.operand(0).is("moore.variable")
            || !op.operand(1).is("moore.constant")
        {
            return Ok(());
        }
        writes.push(op);
    }
    // Last write wins inside a block. Separate initial blocks must agree.
    let mut assigned = HashSet::new();
    for op in writes.into_iter().rev() {
        let var = op.operand(0).producer().expect("verified variable");
        if !assigned.insert(var) {
            continue;
        }
        let value = op.operand(1);
        if var.operand_count() > 0 && var.operand(0) != value {
            return Err(format!(
                "Conflicting Verilog initial values at {}",
                op.location()
            ));
        }
        var.set_operands(&[value]);
    }
    proc.erase()
}

fn mark(sig: Op<'_>) -> Result<()> {
    let origin = sig.loc();
    if !unsafe {
        mlirLocationIsAName(origin)
            && identifier(mlirLocationNameGetName(origin)) == INITIAL.as_bytes()
    } {
        return Ok(());
    }
    sig.set_loc(unsafe { mlirLocationNameGetChildLoc(origin) });
    if sig.operand_count() == 0 {
        return Err(format!("Missing Verilog initializer at {}", sig.location()));
    }
    let constant = sig
        .operand(0)
        .op("hw.constant")
        .ok_or_else(|| format!("Non-integer Verilog initializer at {}", sig.location()))?;
    sig.set_attr(INITIAL, constant.require("value")?);
    Ok(())
}

fn attach(sig: Op<'_>) -> Result<()> {
    if sig.attr(INITIAL).is_none() {
        return Ok(());
    }
    let mut deferred = false;
    for drv in sig
        .result()
        .users()
        .into_iter()
        .filter(|op| op.is("llhd.drv"))
    {
        deferred |= drv.operand_count() == 4;
        if drv.operand(0) == sig.result() {
            if let Some(reg) = drv.operand(1).op("seq.firreg") {
                preset(sig, reg)?;
            }
        }
    }
    // Conditional event controls can still become registers during process
    // specialization. Preserve their initial values for that later rewrite.
    if !deferred {
        sig.remove_attr(INITIAL);
    }
    Ok(())
}

pub(crate) fn preset(sig: Op<'_>, reg: Op<'_>) -> Result<()> {
    if let Some(value) = sig.attr(INITIAL) {
        if reg.attr("preset").is_some_and(|p| p != value) {
            return Err(format!("Conflicting register preset at {}", reg.location()));
        }
        reg.set_attr("preset", value);
    }
    Ok(())
}
