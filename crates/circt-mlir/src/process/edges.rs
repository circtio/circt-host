//! Match edge predicates by SSA identity, independent of port names or
//! sensitivity-list order. A transition is (!past & now) or (past & !now).
use super::{bit, combinational, Process};
use crate::{initializers, ir::*, string, sys::*, Result};

#[derive(Clone, Copy)]
struct Edge<'a> {
    signal: Value<'a>,
    rising: bool,
}

fn inverted(value: Value<'_>) -> Option<Value<'_>> {
    let op = value.op("comb.xor").filter(|op| op.operand_count() == 2)?;
    (0..2)
        .find(|&i| bit(op.operand(1 - i), true))
        .map(|i| op.operand(i))
}

impl Edge<'_> {
    fn asserted(self, predicate: Value<'_>) -> bool {
        if self.rising {
            self.signal == predicate
        } else {
            inverted(predicate) == Some(self.signal)
        }
    }
}

impl<'a> Process<'a> {
    fn match_edge(&self, test: Value<'a>, past: &mut [Option<Value<'a>>]) -> Result<Edge<'a>> {
        if let Some(and) = test.op("comb.and").filter(|op| op.operand_count() == 2) {
            for (i, prev) in self.resume.args().enumerate() {
                let now = self.wait.operand(self.yields + past.len() + i);
                for j in 0..2 {
                    let (a, b) = (and.operand(j), and.operand(1 - j));
                    let rising = inverted(a) == Some(prev) && b == now;
                    let falling = a == prev && inverted(b) == Some(now);
                    if !rising && !falling {
                        continue;
                    }
                    if past[i].is_some() {
                        return Err(self.rw.error("duplicate edge trigger"));
                    }
                    past[i] = Some(self.rw.constant(1, i64::from(!rising))?);
                    return Ok(Edge {
                        signal: now,
                        rising,
                    });
                }
            }
        }
        Err(self.rw.error("unsupported LLHD edge predicate"))
    }

    fn active(&self, edge: Edge<'a>) -> Result<Value<'a>> {
        if edge.rising {
            return Ok(edge.signal);
        }
        self.rw.value(
            "comb.xor",
            edge.signal.ty(),
            &[edge.signal, self.rw.constant(1, 1)?],
            &[],
        )
    }

    // A reset arm must return directly to the wait and either hold or
    // write a literal. A one-bit clear may have been folded into an AND.
    fn reset_arm(
        &self,
        edge: Edge<'a>,
        branch: Op<'a>,
        drives: &[Op<'a>],
    ) -> Result<Option<Vec<Option<Value<'a>>>>> {
        if branch.successors().next() != Some(self.wait.block()) {
            return Ok(None);
        }
        let mut clears = vec![];
        match branch.kind() {
            "cf.cond_br" if edge.asserted(branch.operand(0)) => {
                for drive in drives {
                    let enable = self.incoming(branch, 0, drive.operand(3))?;
                    let data = self.incoming(branch, 0, drive.operand(1))?;
                    if bit(enable, false) {
                        clears.push(None);
                    } else if bit(enable, true) && data.is("hw.constant") {
                        clears.push(Some(data));
                    } else {
                        return Ok(None);
                    }
                }
            }
            "cf.br" => {
                let inactive = Edge {
                    rising: !edge.rising,
                    ..edge
                };
                for drive in drives {
                    let data = self.incoming(branch, 0, drive.operand(1))?;
                    let Some(and) = data.op("comb.and") else {
                        return Ok(None);
                    };
                    let enable = self.incoming(branch, 0, drive.operand(3))?;
                    if !bit(enable, true) || !and.operands().any(|v| inactive.asserted(v)) {
                        return Ok(None);
                    }
                    clears.push(Some(self.rw.constant(1, 0)?));
                }
            }
            _ => return Ok(None),
        }
        Ok(Some(clears))
    }

    fn clock(&self, edge: Edge<'a>) -> Result<Value<'a>> {
        let ty = unsafe { seqClockTypeGet(self.rw.ctx) };
        let clk = self.rw.value("seq.to_clock", ty, &[edge.signal], &[])?;
        if edge.rising {
            return Ok(clk);
        }
        self.rw.value("seq.clock_inv", ty, &[clk], &[])
    }

    pub(super) fn registers(&self, drives: &[Op<'a>]) -> Result<()> {
        let rw = self.rw;
        let gate = self.resume.terminator()?;
        let count = self.resume.args().len();
        if count > 2
            || !gate.is("cf.cond_br")
            || gate.successors().nth(1) != Some(self.wait.block())
        {
            return Err(rw.error("unsupported LLHD trigger control flow"));
        }
        for drive in drives {
            if !bit(self.incoming(gate, 1, drive.operand(3))?, false) {
                return Err(rw.error("drive without a matching clock edge"));
            }
        }
        let mut past = vec![None; count];
        let test = gate.operand(0);
        let (clock, reset, clears) = if count == 1 {
            (
                self.match_edge(test, &mut past)?,
                None,
                vec![None; drives.len()],
            )
        } else {
            let either = test
                .op("comb.or")
                .filter(|op| op.operand_count() == 2)
                .ok_or_else(|| rw.error("unsupported clock/reset condition"))?;
            let a = self.match_edge(either.operand(0), &mut past)?;
            let b = self.match_edge(either.operand(1), &mut past)?;
            let branch = gate
                .successors()
                .next()
                .expect("verified cf.cond_br")
                .terminator()?;
            if let Some(values) = self.reset_arm(b, branch, drives)? {
                (a, Some(self.active(b)?), values)
            } else if let Some(values) = self.reset_arm(a, branch, drives)? {
                (b, Some(self.active(a)?), values)
            } else {
                return Err(rw.error("unrecognized asynchronous reset arm"));
            }
        };
        let clk = self.clock(clock)?;

        // The register now owns the edge. Evaluate the original clocked body
        // once per transition. Nested enables remain in its data path.
        let args = past
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| rw.error("missing trigger"))?;
        self.redirect(&args)?;
        gate.set_operand(0, rw.constant(1, 1)?);
        let time = unsafe { llhdTimeAttrGet(rw.ctx, string("ns"), 0, 0, 1) };
        let delay = rw.value(
            "llhd.constant_time",
            unsafe { llhdTimeTypeGet(rw.ctx) },
            &[],
            &[("value", time)],
        )?;
        for (drive, clear) in drives.iter().zip(clears) {
            let sig = drive.operand(0).producer().expect("verified signal");
            let name = sig.attr("name").unwrap_or_else(|| rw.string(""));
            let data = drive.operand(1);
            let reg = match (reset, clear) {
                (Some(rst), Some(clear)) => rw.create(
                    "seq.firreg",
                    Some(data.ty()),
                    &[data, clk, rst, clear],
                    &[
                        ("name", name),
                        ("isAsync", unsafe { mlirUnitAttrGet(rw.ctx) }),
                    ],
                )?,
                _ => rw.create(
                    "seq.firreg",
                    Some(data.ty()),
                    &[data, clk],
                    &[("name", name)],
                )?,
            };
            initializers::preset(sig, reg)?;
            let next = rw.value(
                "comb.mux",
                data.ty(),
                &[drive.operand(3), data, reg.result()],
                &[],
            )?;
            reg.set_operand(0, next);
            drive.set_operands(&[sig.result(), reg.result(), delay]);
        }
        combinational(rw, self.wait)
    }

    // A direct sample with a single sensitivity bit responds to either
    // transition. It must hold its value between transitions.
    pub(super) fn dual_edge(&self, drives: &[Op<'a>]) -> Result<bool> {
        let [drive] = drives else { return Ok(false) };
        let branch = self.resume.terminator()?;
        if self.wait.operand_count() != self.yields + 1
            || !branch.is("cf.br")
            || branch.successors().next() != Some(self.wait.block())
        {
            return Ok(false);
        }
        let rw = self.rw;
        let now = self.wait.operand(self.yields);
        let data = self.incoming(branch, 0, drive.operand(1))?;
        if integer_width(now.ty()) != Some(1)
            || data == now
            || !data
                .argument()
                .is_some_and(|(owner, _)| owner == rw.anchor.block())
            || !bit(self.incoming(branch, 0, drive.operand(3))?, true)
        {
            return Ok(false);
        }
        let clk = self.clock(Edge {
            signal: now,
            rising: true,
        })?;
        let inv = rw.value("seq.clock_inv", clk.ty(), &[clk], &[])?;
        let name = [("name", rw.string(""))];
        let rise = rw.create("seq.firreg", Some(data.ty()), &[data, clk], &name)?;
        let fall = rw.create("seq.firreg", Some(data.ty()), &[data, inv], &name)?;
        let sig = drive.operand(0).producer().expect("verified signal");
        initializers::preset(sig, rise)?;
        initializers::preset(sig, fall)?;
        let sample = rw.value(
            "comb.mux",
            data.ty(),
            &[now, rise.result(), fall.result()],
            &[],
        )?;
        drive.set_operands(&[sig.result(), sample, drive.operand(2)]);
        rw.anchor.erase()?;
        Ok(true)
    }
}
