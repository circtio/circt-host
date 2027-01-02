//! Each LLHD writer has a private register whose hold arm is local and
//! whose updated word is injected into a shared probe. Fuse the writers
//! into one FIR memory with a separate clock for each port.
use crate::{ir::*, rewrite::Rewriter, sys::*, Result};
use std::collections::HashSet;

fn zero_image(v: Value<'_>) -> bool {
    let Some(constant) = v.op("hw.aggregate_constant") else {
        return false;
    };
    let Ok(mut fields) = constant.require("fields").and_then(elements) else {
        return false;
    };
    fields.all(|word| uint(word) == Ok(0))
}

pub(super) fn fuse<'a>(
    rw: Rewriter<'a>,
    ty: MlirType,
    probes: &[Op<'a>],
    drivers: Vec<Value<'a>>,
) -> Result<()> {
    let [probe] = probes else {
        return Err(rw.error("expected one shared memory probe"));
    };
    let probe = probe.result();
    // SAFETY: Caller checked hwTypeIsAArrayType. Refuse non-static sizes.
    let element = unsafe { hwArrayTypeGetElementType(ty) };
    let depth = unsafe { hwArrayTypeGetSize(ty) };
    let width = integer_width(element)
        .filter(|&w| w != 0 && depth > 0)
        .ok_or_else(|| rw.error("expected an integer memory element"))?;
    let memory_ty = unsafe { seqFirMemTypeGet(rw.ctx, depth as u64, width, std::ptr::null()) };
    let (zero, one) = (rw.i32(0), rw.i32(1));
    let mem = rw.value(
        "seq.firmem",
        memory_ty,
        &[],
        &[
            ("readLatency", zero),
            ("writeLatency", one),
            ("ruw", zero),
            ("wuw", one),
            ("name", rw.anchor.require("name")?),
        ],
    )?;

    // A writer's private path is erased after converting its port. Check
    // everyone's kind and reject duplicated writers before that mutation.
    let mut seen = HashSet::new();
    let mut writers = vec![];
    for driver in drivers {
        if zero_image(driver) {
            continue;
        }
        let reg = driver
            .op("seq.firreg")
            .filter(|r| r.operand_count() == 2 && seen.insert(*r))
            .ok_or_else(|| rw.error("unsupported memory driver or initial image"))?;
        writers.push(reg);
    }
    let first = writers
        .first()
        .ok_or_else(|| rw.error("no clocked writer for shared memory"))?;
    let read_clock = first.operand(1);
    let single_writer = writers.len() == 1;
    for reg in writers {
        write_port(rw, mem, probe, reg, single_writer)?;
    }

    for read in probe.users() {
        if !read.is("hw.array_get") || read.operand(0) != probe {
            return Err(rw.error(format!("unsupported memory probe use {}", read.kind())));
        }
        let port = rw.create(
            "seq.firmem.read_port",
            Some(element),
            &[mem, read.operand(1), read_clock],
            &[],
        )?;
        port.set_loc(read.loc());
        read.result().replace(port.result());
        read.erase()?;
    }
    Ok(())
}

fn write_port<'a>(
    rw: Rewriter<'a>,
    mem: Value<'a>,
    probe: Value<'a>,
    reg: Op<'a>,
    single_writer: bool,
) -> Result<()> {
    let next = reg
        .operand(0)
        .op("comb.mux")
        .ok_or_else(|| rw.error("unsupported memory driver or initial image"))?;
    let enable = next.operand(0);
    // A sole writer can read its held state from the shared probe.
    // With multiple writers each hold must point at its own register.
    let local_hold = next.operand(2) == reg.result();
    if !(local_hold || single_writer && next.operand(2) == probe) {
        return Err(rw.error("memory write does not hold the previous register"));
    }
    let mut update = next.operand(1);
    let select = update.op("comb.mux");
    if let Some(select) = select {
        // GHDL may guard the same write twice, including via an inverted
        // enable. An independent mask cannot be discarded.
        let cond = select.operand(0);
        if cond == enable && select.operand(2) == probe {
            update = select.operand(1);
        } else if select.operand(1) == probe && cond.is("comb.xor") {
            let inv = cond.producer().expect("verified comb.xor");
            if inv.operand_count() != 2
                || inv.operand(0) != enable
                || inv
                    .operand(1)
                    .op("hw.constant")
                    .and_then(|c| c.attr("value"))
                    .and_then(|attr| uint(attr).ok())
                    != Some(1)
            {
                return Err(rw.error("independent write mask"));
            }
            update = select.operand(2);
        } else {
            return Err(rw.error("unsupported nested memory write selector"));
        }
    }
    let inject = update
        .op("hw.array_inject")
        .filter(|op| op.operand(0) == probe)
        .ok_or_else(|| rw.error("expected a shared array injection"))?;
    let sizes = [1, 1, 1, 1, 1, 0];
    let segments = unsafe { mlirDenseI32ArrayGet(rw.ctx, sizes.len() as isize, sizes.as_ptr()) };
    rw.create(
        "seq.firmem.write_port",
        None,
        &[
            mem,
            inject.operand(1),
            reg.operand(1),
            enable,
            inject.operand(2),
        ],
        &[("operandSegmentSizes", segments)],
    )?;
    if reg.result().users().len() != usize::from(local_hold) {
        return Err(rw.error("unexpected additional register use"));
    }
    reg.result().replace(probe);
    for op in [Some(reg), Some(next), select, Some(inject)]
        .into_iter()
        .flatten()
    {
        if op.result().has_users() {
            return Err(rw.error("shared memory update also used outside the write path"));
        }
        op.erase()?;
    }
    Ok(())
}
