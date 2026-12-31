//! The Synth dialect chooses a network on a private projection. State and
//! aggregate updates remain cells for the lane simulator and structural export.
use super::*;

pub(super) fn state_mux(op: &Operation) -> bool {
    op.name == "comb.mux"
        && op
            .results
            .first()
            .is_some_and(|r| r.depth > 0 || op.operands.contains(&r.id))
}
impl Design {
    pub fn synth(&self) -> Res<Module> {
        self.executable()?;
        let mut cells = false;
        let mut primitive = true;
        for name in &self.order {
            for op in &self.definitions[name].operations {
                cells |= state_mux(op) || (op.name == "seq.firreg" && op.output()?.depth > 0);
                if op.name.starts_with("comb.")
                    && !matches!(
                        op.name.as_str(),
                        "comb.and" | "comb.xor" | "comb.or" | "comb.mux"
                    )
                {
                    primitive = false
                }
            }
        }
        let mut legal = vec![
            "hw.array_get",
            "hw.array_create",
            "hw.array_concat",
            "hw.aggregate_constant",
        ];
        if cells || primitive {
            legal.push("comb.mux");
        }
        if primitive {
            legal.extend(["comb.or", "comb.xor"]);
        }
        let convert = format!(
            "--convert-comb-to-synth=additional-legal-ops={}",
            legal.join(",")
        );
        let mut passes = vec![convert.as_str()];
        if !cells && !primitive {
            passes.push("--synth-lower-word-to-bits");
        }
        if !cells {
            passes.extend(["--synth-lower-variadic", "--synth-structural-hash"]);
        }
        passes.extend(["--mlir-disable-threading", "--emit-bytecode"]);
        let input = self
            .tools()
            .host("synth-input", &self.order, self.bytecode())?;
        let code = self
            .tools()
            .opt(&input, &passes)
            .map_err(|e| format!("CIRCT Synth failed for {}\n{e}", self.top()))?;
        let defs = read_definitions(&self.tools().host("inspect", &[] as &[&str], &code)?)?;
        project(&defs, self.top(), "", false, true, &HashMap::new())
    }
}
impl Frame<'_> {
    pub(super) fn gate_expr(&mut self, op: &Operation, args: &[Id]) -> Res<Option<Id>> {
        let width = op.output()?.width;
        match op.name.as_str() {
            "synth.aig.and_inv" => {
                let flags = op
                    .attributes
                    .get("inverted")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty() && a.len() == args.len())
                    .ok_or_else(|| self.unsupported(op, "invalid AND-inverter fan-in"))?;
                let invert = flags
                    .iter()
                    .map(|v| {
                        v.as_u64()
                            .filter(|b| *b <= 1)
                            .map(|b| b as u32)
                            .ok_or("Invalid AND-inverter flag")
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(Some(self.model.expr(Expr::AndInverter(
                    width,
                    args.to_vec(),
                    invert,
                ))));
            }
            "comb.xor" if args.len() == 2 => {
                let mask = ((num_bigint::BigUint::from(1u8) << width) - 1u8).to_string();
                for i in 0..2 {
                    if matches!(&self.model.exprs[args[i]],Expr::Literal(_,s) if s==&mask) {
                        return Ok(Some(self.model.expr(Expr::Unary(
                            width,
                            "~".into(),
                            args[1 - i],
                        ))));
                    }
                }
            }
            "comb.or" | "comb.xor" | "comb.extract" | "comb.concat" | "comb.replicate"
            | "comb.mux" => (),
            other if other.starts_with("comb.") => {
                return Err(self.unsupported(op, "unconverted operation after CIRCT Synth"))
            }
            _ => (),
        }
        Ok(None)
    }
}
