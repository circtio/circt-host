//! Compile a typed adder, replay its annotated FIRRTL, and plug in a custom
//! exporter without shelling out to a language frontend or changing the core.
use circt_core::builder::{Circuit, Direction, Expr, Module};
use circt_core::{Backend, Build, Context, Design, Input, Recipe, LOWERING};
use std::path::Path;
use std::{env, fs};

// A backend can choose its own output format and lowering. This example
// emits a portable HDL artifact for inspection or a downstream simulator.
struct SystemVerilog;

impl Backend for SystemVerilog {
    fn recipe(&self, _: &Design, build: &Build) -> Result<Recipe, String> {
        if !build.options.is_empty() || build.target != "portable" {
            return Err("Expected a portable target and no options".into());
        }
        Ok(Recipe {
            file: "adder.sv".into(),
            tools: [
                ("export".into(), LOWERING.into()),
                ("adapter".into(), 1.into()),
            ]
            .into_iter()
            .collect(),
            options: Default::default(),
            capabilities: vec!["export".into()],
        })
    }
    fn compile(
        &self,
        design: &Design,
        _build: &Build,
        _work: &Path,
        output: &Path,
        _model_id: &str,
    ) -> Result<(), String> {
        fs::write(output, design.verilog(&[])?).map_err(|e| e.to_string())
    }
}

fn main() -> Result<(), String> {
    let ctx = Context::new(env::var_os("CIRCT_HOST_BIN").ok_or("Set CIRCT_HOST_BIN")?);
    let mut adder = Module::new("ByteAdder");
    adder.port("a", Direction::In, 8);
    adder.port("b", Direction::In, 8);
    adder.port("sum", Direction::Out, 9);
    let a = adder.expr(Expr::Signal(8, "a".into()));
    let b = adder.expr(Expr::Signal(8, "b".into()));
    let sum = adder.infix("+", a, b)?;
    adder.connect("sum", sum);

    let circuit = Circuit::new("ByteAdder", vec![adder]);
    let design = ctx.compile(Input::Builder(circuit), None, false)?;
    let replay = ctx.compile(Input::Firrtl(design.firrtl().unwrap()), None, false)?;
    assert_eq!(replay.bytecode(), design.bytecode());
    assert_eq!(design.interface()[2].width, 9);
    let build = Build::new("example-sv", "portable");
    let artifact = design.build_with(&build, &SystemVerilog)?;
    let sv = fs::read_to_string(&artifact.path).map_err(|e| e.to_string())?;
    assert!(sv.contains("module ByteAdder"));
    println!("{sv}");
    Ok(())
}
