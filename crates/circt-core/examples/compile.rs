//! Compile a typed adder, replay its annotated FIRRTL, and plug in a custom
//! exporter without shelling out to a language frontend or changing the core.
use circt_core::builder::{Circuit, Module, Operation, Type};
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
    let byte = Type::Uint { width: Some(8) };
    let a = adder.item(Operation::Input {
        name: "a".into(),
        r#type: byte.clone(),
    });
    let b = adder.item(Operation::Input {
        name: "b".into(),
        r#type: byte,
    });
    let q = adder.item(Operation::Output {
        name: "sum".into(),
        r#type: Type::Uint { width: None },
    });
    let sum = adder.item(Operation::Prim {
        name: "add".into(),
        args: vec![a, b],
        params: vec![],
        signed: false,
    });
    adder.connect(q, sum);

    let circuit = Circuit::new("ByteAdder", vec![adder]);
    let design = ctx.compile(Input::Typed(circuit), None, false)?;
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
