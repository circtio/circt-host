//! Add two bytes and expose the carry bit.
use circt_builder::{Circuit, Direction, Expr, Module};

fn main() -> Result<(), String> {
    let mut adder = Module::new("ByteAdder");
    adder.port("a", Direction::In, 8);
    adder.port("b", Direction::In, 8);
    adder.port("sum", Direction::Out, 9);

    let a = adder.expr(Expr::Signal(8, "a".into()));
    let b = adder.expr(Expr::Signal(8, "b".into()));
    let sum = adder.infix("+", a, b)?;
    adder.connect("sum", sum);

    let emission = Circuit::new("ByteAdder", vec![adder]).emit()?;
    print!("{}", emission.firrtl);
    Ok(())
}
