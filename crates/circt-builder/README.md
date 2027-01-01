# circt-builder

Build typed hardware in Rust and emit replayable FIRRTL. A frontend supplies the
elaborated module definitions, ports, operations, registers and memories. The
builder validates the hierarchy, resolves bindings, sizes arithmetic and emits
the circuit with its source locations. Both the fixed-width Rust API and the
ordered v2 API produce typed operations and share one FIRRTL 7.0.0 writer.
CIRCT lowers the resulting FIRRTL to HW, Comb and Seq.

## Run the byte adder

From the `circt-host` workspace root, run the [complete example](examples/add.rs)
with Cargo. This step only needs Rust and the locked crate dependencies.

```sh
cargo run --locked --quiet -p circt-builder --example add > ByteAdder.fir
```

The example creates two eight-bit inputs and a nine-bit output.

```rust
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
```

`Module::infix` infers a nine-bit addition, preserving the carry when the inputs
sum to 256 or more. Change the output width to eight and compare the emitted
connection. The builder now selects bits 7 through 0 when assigning the result.

Use the repository's pinned `firtool` to inspect the lowered hardware.

```sh
firtool --format=fir --ir-hw ByteAdder.fir
```

The original example produces an `hw.module @ByteAdder` with a `comb.add` on
nine-bit values.

## Writing another frontend

- Each expression ID refers to an earlier operation in its own module. Reuse
  an ID to share an expression. `Module::validate_expressions` checks widths,
  references and roots independently of emission.
- Use `Module::infix` when the language requests width inference. Use
  `Expr::Binary` for an explicitly sized result. Literal values are decimal
  strings so wide integers survive a foreign-language boundary.
- For parameterized generators pass child-first definitions to
  `Hierarchy::names` (the `specialize` request for foreign clients). Each child
  maps an instance name to a preceding definition index. Only colliding base
  names need suffixes. The selected top keeps its public name. Signatures
  include the generator identity, parameters sorted by name, memory contents
  and the specialized child symbols in declaration order.
- Pass the top symbol and all module definitions to `Circuit::new`. The
  returned `Emission` includes FIRRTL, referenced source filenames and latch
  labels. Attach a relative filename and line to an assignment's `origin`
  when the generator has source information.
- To inspect the normalized graph before emission, call
  `let (graph, latches) = circuit.into_typed()?;`. The returned
  `typed::Circuit` can be serialized and replayed by a v2 client. Preserve
  the separate latch labels if the original circuit used transparent holds.
  A direct v2 request requires explicit state.
- Foreign callers can submit either complete input through the native
  `build` operation. Large fixed-width hierarchies can send children first
  and reuse their interfaces. The writer consumes one normalized module at
  a time. See [the API tests](tests/build.rs) for the Rust and batched forms
  of the same circuit and [the conversion tests](tests/normalize.rs) for
  replay, inferred latch labels and memory semantics.
- Use `emit_wrapper` to declare the fixed integer and clock interfaces of an
  existing module. The native design's `wrap` operation derives these types
  from verified hardware and links the implementation.

## Typed construction v2

Use `typed::Circuit` to express a generator that needs inference, flipped
bundles, vectors, selectable instances or clocked checks. One circuit
contains ordered module definitions. Each module owns an `items` array.
An item such as a port, operation, register, memory port or instance
references earlier items by zero-based index. A separate `body` preserves
the source order of connections and nested conditionals, including
last-connect priority. An optional location carries a path and line number.

The arithmetic operations `add_wrap` and `sub_wrap` preserve the maximum
operand width. `add` and `sub` keep the extra result bit. Omit a width to
request inference. An explicit width of zero is valid for unsigned
integers. Use `dshlw` for a dynamic left shift whose result keeps the
width of its left operand. The writer names shared primitives and those
with source locations. Long chains are split into bounded expressions.

A `preset` is an ordered array of decimal strings, one per scalar leaf
in declaration and vector-index order. Presets supply power-on values.
A clocked or asynchronous reset still uses the register’s `init` value.
A memory bank’s optional `initial` holds exactly one word per address.
Use images for small tables. The compiler emits constant vectors for ROMs
and individual registers for writable images supplied to `Memory`.
The fixed-width adapter preserves a packed RAM image as a single vector
register with its original power-on metadata. Banks without an image
remain FIRRTL memories. Port names preserve numeric write priority across
ten or more writers.

To retain a specialized integer binding through HW lowering, add a
`parameter` annotation with the parameter's `name` and decimal string
`value`. The compiler restores the binding on the module and its instances.

Module `domains` declare a class, properties and the associated port or
wire IDs. The compiler infers missing associations and rejects accidental
crossings. A `domain_cast` is an explicit assertion by the author.
The author supplies any synchronizer logic the design requires.

Read the [C adder](../../test/design.c) or run the [typed examples](tests/typed.rs)
with `cargo test --locked -p circt-builder --test typed`. The
[extension tests](tests/advanced.rs) cover specialized operations. Use the
[host API](../../ABI.md) to verify or lower a design and to preserve
verification and property metadata on export.
