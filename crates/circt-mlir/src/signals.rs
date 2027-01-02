//! Resolve the zero-delay LLHD forms that may remain after Deseq. Compare
//! SSA identity throughout, including feedback, reset predicates and ports.
use crate::{ir::*, rewrite::Rewriter, sys::*, Module, Result};
use std::collections::{HashMap, HashSet};

mod memory;

impl Module<'_> {
    pub fn resolve_signals(self, buses: &[String]) -> Result<Vec<u8>> {
        let buses: HashSet<_> = buses.iter().map(String::as_str).collect();
        for module in definitions(self.op()) {
            resolve_module(module, &buses)?;
        }
        self.verify("Invalid normalized signal wiring")?;
        self.project(&[], false)
    }
}

fn resolve_module(module: Op<'_>, buses: &HashSet<&str>) -> Result<()> {
    let symbol = module.name("sym_name")?;
    let mut signals = Vec::new();
    let mut initializers = Vec::new();
    let mut times = Vec::new();
    let mut aliases = Vec::new();
    // MLIR use lists are unordered. Index write operations in declaration
    // order but defer reading their operands until forwarded probes resolve.
    let mut writers: HashMap<_, Vec<_>> = HashMap::new();
    let mut seen = HashSet::new();
    for op in module.operations() {
        match op.kind() {
            "llhd.sig" => signals.push(op),
            "llhd.constant_time" => times.push(op),
            "llhd.delay" => aliases.push(op),
            "llhd.drv" if op.operand_count() == 3 => {
                writers.entry(op.operand(0)).or_default().push(op)
            }
            "llhd.drv" if op.operand_count() == 4 => {
                if let Some(process) = op.operand(3).op("llhd.process") {
                    if seen.insert(process) {
                        initializers.push(process);
                    }
                }
            }
            _ => {}
        }
    }
    // Sig2Reg materializes a directly driven probe as an llhd.delay.
    // Resolve it before following the writers so their inputs stay in SSA.
    for alias in aliases {
        if !immediate(alias.require("delay")?) {
            return Err(format!("{symbol}: delayed driver at {}", alias.location()));
        }
        if alias.result() == alias.operand(0) {
            return Err(format!("{symbol}: cyclic delay at {}", alias.location()));
        }
        alias.result().replace(alias.operand(0));
        alias.erase()?;
    }
    while !signals.is_empty() {
        let count = signals.len();
        let mut pending = vec![];
        for sig in signals {
            let users = sig.result().users();
            if users
                .iter()
                .any(|op| op.is("llhd.drv") && op.operand(1).is("llhd.prb"))
            {
                pending.push(sig);
            } else {
                let name = sig.name("name").unwrap_or_else(|_| "<unnamed>".to_owned());
                let label = format!("{symbol}.{name}");
                let rw = Rewriter::new(sig, &label);
                let drivers = writers
                    .remove(&sig.result())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|op| op.operand(1))
                    .collect();
                resolve(rw, users, drivers, buses.contains(label.as_str()))?;
            }
        }
        if pending.len() == count {
            return Err(format!(
                "{symbol}: unresolved LLHD probe cycle at {}",
                pending[0].location()
            ));
        }
        signals = pending;
    }
    for process in initializers {
        if process.results().any(Value::has_users) {
            return Err(format!(
                "LLHD initializer also drives another use at {}",
                process.location()
            ));
        }
        process.erase()?;
    }
    for time in times {
        if time.result().has_users() {
            return Err(format!("Unresolved LLHD timing at {}", time.location()));
        }
        time.erase()?;
    }
    Ok(())
}

fn resolve<'a>(
    mut rw: Rewriter<'a>,
    users: Vec<Op<'a>>,
    mut drivers: Vec<Value<'a>>,
    wired: bool,
) -> Result<()> {
    let sig = rw.anchor;
    let mut probes = Vec::new();
    let mut drives = Vec::new();
    let mut conditional = Vec::new();
    let mut locations = vec![rw.loc];
    for op in users {
        if op.is("llhd.prb") {
            probes.push(op);
            continue;
        }
        if !op.is("llhd.drv")
            || !matches!(op.operand_count(), 3 | 4)
            || op.operand(0) != sig.result()
        {
            return Err(rw.error(format!("unsupported driver {}", op.kind())));
        }
        if op.operand_count() == 4 {
            conditional.push(op);
        }
        let delay = op
            .operand(2)
            .op("llhd.constant_time")
            .ok_or_else(|| rw.error("dynamic driver delay"))?;
        let time = delay.require("value")?;
        if !unsafe {
            llhdAttrIsATimeAttr(time)
                && llhdTimeAttrGetSeconds(time) == 0
                && llhdTimeAttrGetDelta(time) == 0
                && llhdTimeAttrGetEpsilon(time) <= 1
        } {
            return Err(rw.error("delayed driver"));
        }
        drives.push(op);
        locations.push(op.loc());
    }
    rw.loc = unsafe {
        mlirLocationFusedGet(
            rw.ctx,
            locations.len() as isize,
            locations.as_ptr(),
            MlirAttribute {
                ptr: std::ptr::null(),
            },
        )
    };
    if drivers.len() + conditional.len() != drives.len() {
        return Err(rw.error("unexpected nested driver"));
    }
    for op in conditional {
        if !redundant_reset(op, &drivers) && !constant_initializer(op, &mut drivers) {
            return Err(rw.error("unsupported conditional LLHD driver (Nonconstant LLHD initial drive enable or unmatched reset)"));
        }
    }
    for op in drives {
        op.erase()?;
    }
    // The initializer is optional. The reference always carries the element type.
    if probes.is_empty() && drivers.is_empty() {
        return sig.erase();
    }
    let ty = unsafe { llhdRefTypeGetNestedType(sig.result().ty()) };
    if drivers.len() > 1 && unsafe { hwTypeIsAArrayType(ty) } {
        memory::fuse(rw, ty, &probes, drivers)?;
    } else {
        let replacement = scalar(rw, ty, &drivers, wired)?;
        for probe in &probes {
            probe.result().replace(replacement);
        }
    }
    for probe in probes {
        probe.erase()?;
    }
    sig.erase()
}

fn scalar<'a>(
    rw: Rewriter<'a>,
    ty: MlirType,
    drivers: &[Value<'a>],
    wired: bool,
) -> Result<Value<'a>> {
    match drivers {
        [] if rw.anchor.operand_count() == 1 => return Ok(rw.anchor.operand(0)),
        [] => return Err(rw.error("undriven LLHD signal without an initializer")),
        [single] => return Ok(*single),
        _ if wired => return rw.value("comb.or", ty, drivers, &[]),
        [a, b] => {
            for (reg, init) in [(a, b), (b, a)] {
                if let (Some(reg), Some(init)) = (reg.op("seq.firreg"), init.op("hw.constant")) {
                    let value = init.require("value")?;
                    if reg.attr("preset").is_some_and(|previous| previous != value) {
                        return Err(rw.error("conflicting initial values"));
                    }
                    reg.set_attr("preset", value);
                    return Ok(reg.result());
                }
            }
        }
        _ => {}
    }
    Err(rw.error("multiple drivers require explicit resolution"))
}

/// A one-shot process must be a single block, ending in halt, with no
/// effects. The value is a specific result, not necessarily the first.
fn one_shot<'a>(value: Value<'a>, allowed: &str) -> Option<(Op<'a>, Op<'a>, Value<'a>)> {
    let process = value.op("llhd.process")?;
    if process.blocks().count() != 1
        || process
            .operations()
            .any(|op| !op.is(allowed) && !op.is("llhd.halt"))
    {
        return None;
    }
    let halt = process
        .body()?
        .terminator()
        .ok()
        .filter(|op| op.is("llhd.halt"))?;
    Some((process, halt, halt.operands().nth(value.result_number())?))
}

// firtool's async reset initializer may halt with the reset predicate and
// also its replication. Fold only when both predicate and clear value match.
fn redundant_reset(drive: Op<'_>, drivers: &[Value<'_>]) -> bool {
    let [driver] = drivers else { return false };
    let Some(reg) = driver.op("seq.firreg") else {
        return false;
    };
    if reg.operand_count() != 4 || reg.attr("isAsync").is_none() {
        return false;
    }
    let Some((process, halt, predicate)) = one_shot(drive.operand(3), "comb.replicate") else {
        return false;
    };
    let reset = reg.operand(2);
    let Some(clear) = reg
        .operand(3)
        .op("hw.constant")
        .filter(|_| predicate == reset)
    else {
        return false;
    };
    let data = drive.operand(1);
    if let Some(constant) = data.op("hw.constant") {
        return constant.attr("value") == clear.attr("value");
    }
    if data.producer() != Some(process) {
        return false;
    }
    let Some(rep) = halt
        .operands()
        .nth(data.result_number())
        .and_then(|v| v.op("comb.replicate"))
    else {
        return false;
    };
    let ty = clear.result().ty();
    rep.operand(0) == reset
        && integer_width(ty).is_some()
        && clear.attr("value") == Some(unsafe { mlirIntegerAttrGet(ty, -1) })
}

fn constant_initializer<'a>(drive: Op<'a>, drivers: &mut Vec<Value<'a>>) -> bool {
    let Some((_, _, predicate)) = one_shot(drive.operand(3), "hw.constant") else {
        return false;
    };
    let Some(enable) = predicate.op("hw.constant") else {
        return false;
    };
    if enable.attr("value") == Some(unsafe { mlirIntegerAttrGet(predicate.ty(), 0) }) {
        return true;
    }
    let data = drive.operand(1);
    if !data.is("hw.constant") || drivers.len() != 1 || !drivers[0].is("seq.firreg") {
        return false;
    }
    drivers.push(data);
    true
}
