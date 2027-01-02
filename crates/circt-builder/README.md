# circt-builder

Build typed hardware in Rust and emit replayable FIRRTL. A frontend supplies the
elaborated module definitions, ports, operations, registers and memories. The
builder validates the hierarchy, resolves types and widths, and emits
FIRRTL 7.0.0 with source locations. CIRCT lowers that text to HW, Comb and Seq.
Rust and foreign clients use the same ordered v2 operations.

## Run the byte adder

From the `circt-host` workspace root, run the [complete example](examples/add.rs)
with Cargo. This step only needs Rust and the locked crate dependencies.

```sh
cargo run --locked --quiet -p circt-builder --example add > ByteAdder.fir
```

The example creates two eight-bit inputs and a nine-bit output.

```rust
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
```

The `add` operation infers a nine-bit sum. The output receives that type
from the connection. Use `add_wrap` instead to discard the carry and infer
an eight-bit sum.

Use the repository's pinned `firtool` to inspect the lowered hardware.

```sh
firtool --format=fir --ir-hw ByteAdder.fir
```

The original example produces an `hw.module @ByteAdder` with a `comb.add` on
nine-bit values.

## Writing another frontend

- Resolve parameters and stable module names in the generator. Submit
  each specialized module once, before its parents. A reusable subexpression
  needs just one item and can have many indexed references.
- Use `Circuit::new` with the top symbol and module definitions. Its
  `emit` method returns an `Emission` with annotated FIRRTL, referenced
  files and latch labels. Attach a `loc` pair of filename and line to
  generator declarations and connections.
- Use the [typed schema](https://github.com/circtio/circt-contracts/blob/main/schemas/construction-v2.schema.json)
  for the same circuit over the C ABI. Large designs can send child-first
  groups, passing only the interfaces needed by each new group. See the
  [API guide](../../ABI.md#migration-and-batching) and
  [batch tests](tests/construction.rs).
- Declare transparent holds with `{"kind":"latch","signal":"q"}` in
  the module's `annotations`. The compiler validates feedback throughout
  the hierarchy whenever a latch is declared.
- The native design's `wrap` operation links a typed wrapper to verified
  hardware and checks its fixed integer and clock interfaces. Optional
  instance `parameters` assert existing integer bindings. Regular typed
  instances name a specialized module directly.

## Typed construction v2

Use `Circuit` to express a generator that needs inference, flipped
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
and a single vector register with packed startup metadata for writable
images. Banks without an image remain FIRRTL memories. A bank with no
active ports is validated and omitted from the emitted hardware. Port names preserve numeric write priority across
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
