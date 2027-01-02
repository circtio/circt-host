# CIRCT native compiler

Build hardware in Rust or through a [C ABI](include/circtio.h), inspect the
verified design, and choose a simulator. The [Ruby SDK](https://github.com/circtio/circt-rb)
uses this library. A Rust or C client can use it independently.

~~~text
         Ruby generators           Rust and C clients
                      \          /
                   typed construction v2
                            |
                     FIRRTL 7.0.0 <------------ FIRRTL / Chisel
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
[firtool-1.162.0](https://github.com/llvm/circt/releases/tag/firtool-1.162.0).
Set `CIRCT_ROOT` to its unpacked prefix. Run the following from this checkout
on Linux x86-64 or Apple Silicon with macOS 15 and newer.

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

On macOS 15 or later, use native Apple Silicon tools and set
`MACOSX_DEPLOYMENT_TARGET=15.0`. Intel Macs require a source build
of the same release with shared libraries. Use the native architecture
for the compiler, workers and Rust client.

The Rust `Context` accepts the worker directory. The C API accepts its
absolute UTF-8 path. Clients locate the library separately. The Ruby
`CIRCT_HOST_BIN` override expects the library and workers in one directory.

## Use a frontend or backend

* With `circt_core`, call `Context::compile` with
  [`Input::Typed`](crates/circt-builder/README.md#typed-construction-v2),
  `Input::Firrtl` or `Input::Mlir`. The last form accepts assembly or
  bytecode. Pass the desired top for a multi-root library. A design owns
  its data and can outlive its context.
* A frontend runs its generators, resolves module specializations and
  submits one ordered **circt.construction.v2** circuit. The builder checks
  types, connections and hierarchy, resolves inferred widths and emits
  FIRRTL 7.0.0 with source locations. Keep the exact emitted text and
  latch policy to replay a build. Existing FIRRTL 5.1 files work as
  external inputs. Explicit transparent latches use checked lowering.
* Update clients, library and workers together for **ABI 2 and protocol 2**.
  Construction v1, specialization requests and the infix width query have
  been removed. [The API guide](ABI.md) covers migration and large batches.
  The separate `circt-projection` crate describes verified hardware for
  simulation and raising. Source generators use `circt-builder`.
* Use `Design::build_model` with `interpreter`, `jit`, `compiler`,
  `arcilator` or `verilator`. The Rust engines consume an RHDP v1 plan.
  The RTL adapters compile a private copy and accept portable scalar
  ports up to 1,048,576 bits. Ports above 64 bits use indexed little-endian
  word transfers. Existing scalar models remain loadable. The adapters
  require C++ and the matching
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
The [adder examples](test/design.c) use typed construction for an
eight-bit wrapping increment and a sum with an inferred nine-bit output. The
[register test](test/session.c) replays a saved 193-bit register after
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

The internal `RHDL-CAPI-5` records stay between the worker and Rust.
`firrtl-attributes` restores specialized parameters, presets and named
ROMs using typed operations. For FIRRTL 7, this pass and `link-wrapper`
return verified bytecode to the host. The host prints it with `circt-opt`
to preserve source locations on HW ports as well as operations.
`verilog-presets` packs initialized array
registers on a private copy so declaration initializers use constants at
time zero. `arc-presets` also handles tied-high clocks on the Arcilator
copy. The shared hardware model retains its original storage and clocks.
When a common subexpression feeds multiple outputs, the source map
retains the operation and output locations together. The worker passes
those locations separately so the name of a port cannot hide the
register that drives it. This keeps the register available for inspection
immediately after reset, before a simulation step.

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
