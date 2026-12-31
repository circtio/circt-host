# CIRCT native compiler

Build hardware in Rust or through a [C ABI](include/circtio.h), inspect the
verified design, and choose a simulator. The [Ruby SDK](https://github.com/circtio/circt-rb)
uses this library. A Rust or C client can use it independently.

~~~text
      Rust builder or frontend construction batch
                            |
                 annotated FIRRTL 5.1.0 <---- FIRRTL / Chisel
                            |
                    pinned CIRCT passes
                            |
  HW MLIR or bytecode ---> Design <----------- Verilog / mixed sources
                            |
             +--------------+----------------+
             |              |                |
       verified views   Rust plan v1     private RTL copies
       and source map   interpreter      Arcilator
       Synth, HDL       JIT, compiler    Verilator
~~~

Source lifting has a separate entry. It reads typed Moore and Slang facts,
FIRRTL or verified HW operations before emitting an editable source plan.
See [import and raising](crates/circt-import/README.md) for configuration
labels, unsupported behavior and the boundary between recovery and printing.

## Build a design

Install stable Rust and the **full shared** distribution of
[firtool-1.143.0](https://github.com/llvm/circt/releases/tag/firtool-1.143.0).
Set `CIRCT_ROOT` to its unpacked prefix. Run the following from this checkout
on Linux x86-64 or Intel macOS 15 and newer.

~~~sh
export PATH="$CIRCT_ROOT/bin:$PATH"
export CIRCT_HOST_BIN="$PWD/target/debug"
cargo build --locked --workspace
cargo run --locked -p circt-core --example compile
~~~

The [example](crates/circt-core/examples/compile.rs) constructs an adder,
checks that FIRRTL replay produces identical bytecode and exports the
nine-bit result through a custom backend. The [builder alone](crates/circt-builder/README.md)
can construct and print FIRRTL without CIRCT installed. The core checks the
pinned tools before verifying any new design.

On Apple Silicon, install Rosetta for the pinned x86-64 tools. Build the
client library for the local process and only the workers for Intel.
The pinned `llc` supports x86. Arcilator uses the native Clang from
Xcode Command Line Tools to compile generated LLVM IR for arm64.

~~~sh
export PATH="$CIRCT_ROOT/bin:$PATH"
export MACOSX_DEPLOYMENT_TARGET=15.0
rustup target add x86_64-apple-darwin
cargo build --locked -p circt-capi
cargo build --locked -p circt-worker --target x86_64-apple-darwin
export CIRCT_HOST_BIN="$PWD/target/x86_64-apple-darwin/debug"
cargo run --locked -p circt-core --example compile
~~~

The Rust `Context` accepts the worker directory. The C API accepts its
absolute UTF-8 path. Clients locate the library separately. The Ruby
`CIRCT_HOST_BIN` override expects the library and workers in one directory.

## Use a frontend or backend

* With `circt_core`, call `Context::compile` with `Input::Builder`,
  `Input::Firrtl` or `Input::Mlir`. The last form accepts assembly or
  bytecode. Pass the desired top for a multi-root library. A design owns
  its data and can outlive its context.
* Each frontend may run generators, record source spans and print source
  in its own language. The builder owns specialization, operand sizing,
  hierarchy checks, register and memory semantics and annotated FIRRTL
  emission. Keep the exact emitted text to replay a build. Explicit
  transparent latches use a separate checked lowering mode.
* Use `Design::build_model` with `interpreter`, `jit`, `compiler`,
  `arcilator` or `verilator`. The Rust engines consume an RHDP v1 plan.
  The RTL adapters compile a private copy and accept portable scalar
  ports between one and 64 bits. They require C++ and the matching
  backend tools, including Verilator 5.048 for that backend.
* Implement [`Backend`](crates/circt-backends/src/model.rs) and call
  `Design::build_with` for a custom backend. Its recipe supplies the
  tool identity, options, capabilities and output filename. The compiler
  stages the build and publishes a checked manifest and payload atomically.
  A custom format needs a matching loader.
* `Model::load` checks target, ABI, requested identity and file digests
  before use. `Session::open` loads **trusted** native libraries. The
  [runtime repository](https://github.com/circtio/circt-runtime) supplies
  the Rust engine libraries. An already built interpreter or standalone
  RTL model can run without CIRCT. A JIT or compiler engine may need its
  own runtime or code generation tools.

## Run the C examples

From the standard debug build run these commands. On Apple Silicon
`target/debug` still contains the host-architecture library.

~~~sh
for example in abi design session; do
  cc -Wall -Wextra -Werror -Iinclude "test/$example.c" \
    -Ltarget/debug -lcirctio -Wl,-rpath,"$PWD/target/debug" -o "target/$example"
done
target/abi "$CIRCT_HOST_BIN"
target/design "$CIRCT_HOST_BIN"
target/session "$CIRCT_HOST_BIN" verilator ""
~~~

The [ownership test](test/abi.c) checks stale handles and short buffers.
The [incrementer](test/design.c) shows construction, compilation and
queries. The [register test](test/session.c) opens a saved model after
releasing the compiler. See the [ABI guide](ABI.md) for command shapes.

## Isolation and tests

`libcirctio` uses no LLVM symbols. Each worker links to the C API of the
selected distribution. The process boundary isolates LLVM versions,
diagnostics and pass failures from the client runtime.

| Worker | Responsibilities |
| --- | --- |
| `circt-worker` | FIRRTL dialect lowering and conversion passes |
| `circt-host` | Typed inspection, symbol selection, metadata, wrapping, synthesis and ARC preparation |
| `circt-host-import` | Initializers and SCF conversion with the extra import pass libraries |

The internal `RHDL-CAPI-4` records stay between the worker and Rust.
`firrtl-attributes` restores specialized parameters, presets and named
ROMs using typed operations. `arc-presets` adapts packed power-on values
and tied-high clocks only on the private Arcilator copy.

For the complete Linux test run, install Python 3 with `pyslang==10.0.0`
and both RTL toolchains. Set `CIRCT_SLANG_PYTHON` to the Python interpreter
if it is outside PATH.

~~~sh
cargo test --locked --workspace -- --include-ignored
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
~~~

CMake 3.20 or newer wraps the same Cargo build and provides the standalone
worker protocol tests. A CMake install places workers in `bin`, the
library in `lib` and the header in `include`.

~~~sh
cmake -S . -B build -DCMAKE_BUILD_TYPE=Debug
cmake --build build
ctest --test-dir build --output-on-failure
cmake --install build --prefix "$PWD/install"
~~~
