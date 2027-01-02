//! Add two bytes and expose the carry bit.
use circt_builder::{Circuit, Module, Operation, Type};

fn main() -> Result<(), String> {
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

    let emission = Circuit::new("ByteAdder", vec![adder]).emit()?;
    print!("{}", emission.firrtl);
    Ok(())
}
