//! Specialize the forms left by LLHD Deseq for the two-state RTL profile.
//! Preserve the CFG. CIRCT checks sensitivity, unrolls statically bounded
//! loops, folds branch arguments and converts the result to multiplexers.
use crate::{ir::*, rewrite::Rewriter, sys::*, Module, Result};
use std::collections::HashSet;

mod edges;

impl Module<'_> {
    pub fn lower_processes(self) -> Result<Vec<u8>> {
        for module in definitions(self.op()) {
            let label = format!("{} LLHD process", module.name("sym_name")?);
            for process in module
                .operations()
                .filter(|op| matches!(op.kind(), "llhd.process" | "llhd.combinational"))
            {
                lower(Rewriter::new(process, &label))?;
            }
        }
        self.verify("Invalid LLHD process specialization")?;
        self.project(&[], false)
    }
}

fn lower(rw: Rewriter<'_>) -> Result<()> {
    let process = rw.anchor;
    let first = process
        .body()
        .ok_or_else(|| rw.error("missing entry"))?
        .terminator()?;
    if first.is("llhd.halt") {
        return Ok(()); // Signal resolution checks single-block initializers.
    }
    let region = process.is("llhd.combinational");
    let mut exit = None;
    for op in process.operations() {
        if op.is("comb.icmp") {
            narrow_loop_bound(rw, op)?;
        }
        if region {
            continue;
        }
        match op.kind() {
            "llhd.wait" | "llhd.halt" => {
                if exit.replace(op).is_some() {
                    return Err(rw.error("multiple waits or exits"));
                }
            }
            "cf.br" | "cf.cond_br" | "hw.bitcast" | "hw.constant" => {}
            k if k.starts_with("comb.") || k.starts_with("hw.array_") => {}
            k => return Err(rw.error(format!("unsupported operation {k}"))),
        }
    }
    if region {
        return Ok(());
    }
    let drives = conditional_drives(rw)?;
    let exit = exit.ok_or_else(|| rw.error("expected a single initial wait"))?;
    if exit.is("llhd.halt") {
        return initializer(rw, exit, &drives);
    }
    Process::new(rw, first, exit)?.specialize(&drives)
}

fn conditional_drives(rw: Rewriter<'_>) -> Result<Vec<Op<'_>>> {
    let mut drives = Vec::new();
    let mut seen = HashSet::new();
    for op in rw.anchor.results().flat_map(Value::users) {
        if !seen.insert(op) {
            continue;
        }
        if !op.is("llhd.drv")
            || op.operand_count() != 4
            || !op.operand(0).is("llhd.sig")
            || !op.operand(2).is("llhd.constant_time")
        {
            return Err(rw.error("expected conditional signal drives"));
        }
        let time = op
            .operand(2)
            .producer()
            .expect("verified constant time")
            .require("value")?;
        if !unsafe {
            llhdAttrIsATimeAttr(time)
                && llhdTimeAttrGetSeconds(time) == 0
                && llhdTimeAttrGetDelta(time).saturating_add(llhdTimeAttrGetEpsilon(time)) <= 1
        } {
            return Err(rw.error("delayed driver"));
        }
        drives.push(op);
    }
    Ok(drives)
}

struct Process<'a> {
    rw: Rewriter<'a>,
    first: Op<'a>,
    wait: Op<'a>,
    resume: Block<'a>,
    yields: usize,
    observed: usize,
}

impl<'a> Process<'a> {
    fn new(rw: Rewriter<'a>, first: Op<'a>, wait: Op<'a>) -> Result<Self> {
        if !first.is("cf.br") || first.successors().next() != Some(wait.block()) {
            return Err(rw.error("expected a single initial wait"));
        }
        let sizes = wait.require("operandSegmentSizes")?;
        let yields = rw.anchor.results().len();
        if !unsafe {
            mlirAttributeIsADenseI32Array(sizes)
                && mlirDenseArrayGetNumElements(sizes) == 4
                && mlirDenseI32ArrayGetElement(sizes, 0) as usize == yields
                && mlirDenseI32ArrayGetElement(sizes, 1) == 0
        } {
            return Err(rw.error("timed or malformed wait"));
        }
        let observed = unsafe { mlirDenseI32ArrayGetElement(sizes, 2) as usize };
        let resume = wait
            .successors()
            .next()
            .ok_or_else(|| rw.error("missing resume block"))?;
        Ok(Self {
            rw,
            first,
            wait,
            resume,
            yields,
            observed,
        })
    }

    fn specialize(self, drives: &[Op<'a>]) -> Result<()> {
        for drive in drives {
            if !bit(self.incoming(self.first, 0, drive.operand(3))?, false) {
                return Err(self.rw.error("initial drive before wait"));
            }
        }
        let count = self.resume.args().len();
        if count == 0 {
            if self.dual_edge(drives)? {
                return Ok(());
            }
            self.observe_partial_writes(drives);
            // Start at the first observed event. LLHD LowerProcesses will
            // independently reject an incomplete sensitivity list.
            return self.redirect(&[]);
        }
        if self.observed != count || self.wait.operand_count() != self.yields + 2 * count {
            return Err(self.rw.error("incomplete trigger list"));
        }
        for i in 0..count {
            let signal = self.wait.operand(self.yields + count + i);
            if !self
                .wait
                .operands()
                .skip(self.yields)
                .take(count)
                .any(|v| v == signal)
            {
                return Err(self.rw.error("unobserved edge input"));
            }
        }
        self.registers(drives)
    }

    /// Follow one incoming edge from a process result to the value that
    /// would be yielded. A conditional branch packs both successor lists.
    fn incoming(&self, branch: Op<'a>, dest: usize, result: Value<'a>) -> Result<Value<'a>> {
        if result.producer() != Some(self.rw.anchor) {
            return Ok(result);
        }
        let value = self.wait.operand(result.result_number());
        let Some((block, i)) = value
            .argument()
            .filter(|(block, _)| *block == self.wait.block())
        else {
            return Ok(value);
        };
        let mut offset = usize::from(branch.is("cf.cond_br"));
        for successor in branch.successors().take(dest) {
            offset += successor.args().len();
        }
        branch
            .operands()
            .nth(offset + i)
            .filter(|_| branch.successors().nth(dest) == Some(block))
            .ok_or_else(|| self.rw.error("missing incoming edge"))
    }

    fn redirect(&self, args: &[Value<'a>]) -> Result<()> {
        // SAFETY: The destination and copied arguments belong to the same
        // live process. MLIR takes the branch before removing its predecessor.
        unsafe {
            let mut state = mlirOperationStateGet(crate::string("cf.br"), self.first.loc());
            mlirOperationStateAddSuccessors(&mut state, 1, &self.resume.0);
            if !args.is_empty() {
                mlirOperationStateAddOperands(
                    &mut state,
                    args.len() as isize,
                    args.as_ptr().cast(),
                );
            }
            let branch = mlirOperationCreate(&mut state);
            if branch.ptr.is_null() {
                return Err(self.rw.error("failed to construct cf.br"));
            }
            mlirBlockInsertOwnedOperationBefore(self.first.block().0, self.first.0, branch);
        }
        self.first.erase()
    }

    // Slice assignments read the untouched bits of the bus they build.
    // Observe their self-probes without masking missing external inputs.
    fn observe_partial_writes(&self, drives: &[Op<'a>]) {
        let mut operands: Vec<_> = self.wait.operands().collect();
        for drive in drives {
            for user in drive
                .operand(0)
                .users()
                .into_iter()
                .filter(|u| u.is("llhd.prb"))
            {
                let probe = user.result();
                if probe
                    .users()
                    .iter()
                    .any(|op| op.parent() == Some(self.rw.anchor))
                    && !operands[self.yields..].contains(&probe)
                {
                    operands.push(probe);
                }
            }
        }
        if operands.len() != self.wait.operand_count() {
            let sizes = [
                self.yields as i32,
                0,
                (operands.len() - self.yields) as i32,
                0,
            ];
            self.wait.set_operands(&operands);
            self.wait.set_attr("operandSegmentSizes", unsafe {
                mlirDenseI32ArrayGet(self.rw.ctx, 4, sizes.as_ptr())
            });
        }
    }
}

fn bit(value: Value<'_>, expected: bool) -> bool {
    integer_width(value.ty()) == Some(1)
        && value
            .op("hw.constant")
            .and_then(|c| c.attr("value"))
            .and_then(|a| uint(a).ok())
            == Some(u64::from(expected))
}

/// Move the process body into a combinational region, preserving result
/// types, users and locations. Only the final wait/halt becomes a yield.
fn combinational(rw: Rewriter<'_>, exit: Op<'_>) -> Result<()> {
    let process = rw.anchor;
    let count = process.results().len();
    if exit.operand_count() < count {
        return Err(rw.error("missing process yields"));
    }
    let args: Vec<_> = exit.operands().take(count).collect();
    Rewriter::new(exit, rw.label).create("llhd.yield", None, &args, &[])?;
    exit.erase()?;
    let source = process
        .regions()
        .next()
        .ok_or_else(|| rw.error("missing process body"))?;
    // SAFETY: Region ownership transfers exactly once. TakeBody clears the
    // source region. The new operation has exactly one result per old result.
    let replacement = unsafe {
        let region = mlirRegionCreate();
        mlirRegionTakeBody(region, source);
        let mut state = mlirOperationStateGet(crate::string("llhd.combinational"), rw.loc);
        mlirOperationStateAddOwnedRegions(&mut state, 1, &region);
        for value in process.results() {
            mlirOperationStateAddResults(&mut state, 1, &value.ty());
        }
        let op = mlirOperationCreate(&mut state);
        if op.ptr.is_null() {
            return Err(rw.error("failed to construct llhd.combinational"));
        }
        mlirBlockInsertOwnedOperationBefore(process.block().0, process.0, op);
        Op::wrap(op)
    };
    for (old, new) in process.results().zip(replacement.results()) {
        old.replace(new);
    }
    process.erase()
}

// comb::ICmpPredicate values in the pinned API.
const NE: u64 = 1;
const ULT: u64 = 6;

// Verilog may zero-extend a narrow index to match an unsized limit. The
// LLHD unroller expects a block argument on the left and a lossless bound.
fn narrow_loop_bound(rw: Rewriter<'_>, cmp: Op<'_>) -> Result<()> {
    let Some(concat) = cmp
        .operand(0)
        .op("comb.concat")
        .filter(|c| c.operand_count() == 2)
    else {
        return Ok(());
    };
    let Some(rhs) = cmp.operand(1).op("hw.constant") else {
        return Ok(());
    };
    let index = concat.operand(1);
    if uint(cmp.require("predicate")?)? != ULT
        || concat
            .operand(0)
            .op("hw.constant")
            .and_then(|p| p.attr("value"))
            .and_then(|a| uint(a).ok())
            != Some(0)
        || !index
            .argument()
            .is_some_and(|(block, _)| block == cmp.block())
    {
        return Ok(());
    }
    let Ok(bound) = uint(rhs.require("value")?) else {
        return Ok(());
    };
    if let Some(width) = integer_width(index.ty())
        .filter(|&w| w > 0 && w <= 64 && bound.checked_shr(w).unwrap_or(0) == 0)
    {
        let limit = rw.constant(width, bound as i64)?;
        cmp.set_operand(0, index);
        cmp.set_operand(1, limit);
    }
    Ok(())
}

// A multi-block initializer may read its own signal during bitwise writes.
// Substitute the startup image only. Reading an external input is ambiguous.
fn initializer(rw: Rewriter<'_>, halt: Op<'_>, drives: &[Op<'_>]) -> Result<()> {
    let targets: HashSet<_> = drives.iter().map(|d| d.operand(0)).collect();
    for op in rw.anchor.operations() {
        for (i, value) in op.operands().enumerate() {
            let owner = match value.argument() {
                Some((block, _)) => Some(block.parent()),
                None => value.producer().and_then(Op::parent),
            };
            if owner == Some(rw.anchor) || value.is("hw.constant") {
                continue;
            }
            if let Some(probe) = value.op("llhd.prb") {
                let sig = probe.operand(0);
                if let Some(sig) = sig.op("llhd.sig").filter(|_| targets.contains(&sig)) {
                    if sig.operand_count() == 1 && sig.operand(0).is("hw.constant") {
                        op.set_operand(i, sig.operand(0));
                        continue;
                    }
                }
            }
            return Err(rw.error("nonconstant LLHD initial value"));
        }
        // Unsigned i != all-ones is equivalent to i < all-ones.
        if op.is("comb.icmp") {
            let Some(bound) = op.operand(1).op("hw.constant") else {
                continue;
            };
            let predicate = op.require("predicate")?;
            if uint(predicate)? == NE
                && bound.require("value")? == unsafe { mlirIntegerAttrGet(bound.result().ty(), -1) }
            {
                op.set_attr("predicate", unsafe {
                    mlirIntegerAttrGet(mlirAttributeGetType(predicate), ULT as i64)
                });
            }
        }
    }
    combinational(rw, halt)
}
