# Compiler ABI 2

Use [circtio.h](include/circtio.h) for types and signatures. The ABI
accepts byte ranges and returns 64-bit opaque handles. Keep inputs
readable and immutable until the call returns. Strings are UTF-8 without an implicit
trailing NUL. Copy binary outputs by length. An empty range may use a
null pointer.

1. Check `circtio_abi_version() == CIRCTIO_ABI` before creating handles.
2. Call `circtio_context_create` with the absolute worker directory.
   A zero handle signals invalid arguments or an invalid owner.
3. Call `circtio_compile` to obtain a design, `circtio_session_open` for
   a model session, or `circtio_request` for a result. For each nonzero
   handle check `circtio_result_status`. Zero means success, a positive
   status gives a diagnostic and a negative status indicates an invalid
   handle for the operation. Context handles have no result status.
4. For a result or diagnostic, allocate `circtio_result_size` bytes and
   call `circtio_result_copy`. Short buffers return zero without writing.
   Diagnostics are JSON objects with `severity`, `stage` and `message`.
5. Call `circtio_release` once for every nonzero handle, including failed
   results. A second release returns zero. In-flight requests retain
   their owner. New calls on a released handle return zero. A design
   does not borrow the compiler context.

## Build

`circtio_compile` takes one of three formats. `CIRCTIO_MLIR` accepts
HW dialect assembly or bytecode. `CIRCTIO_FIRRTL` accepts the original
FIRRTL text, including existing 5.1 files. `CIRCTIO_BUILDER` accepts a complete
[typed circuit](https://github.com/circtio/circt-contracts/blob/main/schemas/construction-v2.schema.json)
with `"format": "circt.construction.v2"`. The constructor emits FIRRTL 7.0.0.
A compatible context reports `"typed": "circt.construction.v2"` and
`"typed_export": true`. Every `build` response includes
`"construction": "circt.construction.v2"`. See [test/design.c](test/design.c)
for a complete example.

### Migration and batching

Update the header, library, workers and clients together. ABI 2 removes
construction v1, the `specialize` operation and `circtio_infix_width`.
Frontends assign unique module names to each elaborated configuration.
Use ordered typed items and explicit arithmetic choices, including `add`
for a full-width sum and `add_wrap` for a wrapping sum. The builder infers
omitted widths. A `latch` annotation on a wire or output records deliberate
feedback and opts the circuit into validation.

Send a complete circuit to `build` to get annotated FIRRTL. For larger
hierarchies, the same operation can process bounded groups of modules.
Submit children first with `fragment: true`, the same `top` and individual
`modules` arrays. Pass the child `interfaces` back as `dependencies` when
referencing definitions outside a group. Collect `files`, `latches` and
`annotations` from all responses. Request the `header` with the ordered
module `names` and collected `annotations`. Prefix the returned header
to the fragment bodies joined by a single newline and compile the resulting
FIRRTL with the collected latch policy. Features that need circuit-wide
analysis, such as layers and module choices, require a complete circuit.
[The batch tests](crates/circt-builder/tests/construction.rs) demonstrate
the byte-for-byte relationship between the two forms.

The request protocol is versioned independently from the C calling convention.
Check that `capabilities` returns `"protocol":2` and the required features
before sending structured requests. A distributor can run each worker with
`--circtio-protocol` to check its name and protocol number before packaging.
For example, `circt-host-import --circtio-protocol` prints `circt-host-import 2`.

Use flags zero unless requesting `CIRCTIO_ALLOW_LATCHES` for a known
FIRRTL feedback design. An empty top uses the declared or unique root.

`circtio_request` takes an owner, an operation name and a payload. Use
JSON for the structured inputs below. A construction request is temporary.
It is discarded after emission. The design owns its verified MLIR,
bytecode, interface and hierarchy.

| Context operation | Input | Output |
| --- | --- | --- |
| `version` | Empty | Pinned CIRCT release string |
| `capabilities` | `{}` | Request protocol, release, verification, construction and import support |
| `build` | Typed circuit, fragment or header request | `construction` and annotated `firrtl`, source `files` and explicit `latches`, or the requested fragment or header |
| `typed.export` | `circuit` (v2), `target`, positive `bound` for BMC | `text`, `files`, `top`, or bounded results with per-test verdicts |
| `check-tools` | UTF-8 `mlir`, `firrtl` or `builder` | Empty result on success. Optional when a client needs separate toolchain errors. |
| `verify` | MLIR text or bytecode | Verified bytecode |
| `verified` | MLIR text or bytecode | The 64 ASCII hex digits of the design fingerprint followed by the verified bytecode |
| `import.*` and `raise.*` | [Source-specific requests](crates/circt-import/README.md) | Typed source recovery data or compiled hardware |

| Design operation | Input | Output |
| --- | --- | --- |
| `metadata` | Empty | Top, profile, fingerprint, hierarchy, ports and unresolved externals |
| `top-instances` | Empty | Map from direct child instance names to module names |
| `firrtl` | Empty | Original replay input, when supplied |
| `mlir` or `bytecode` | Empty | Assembly or bytes |
| `project` | Empty | Only the selected hierarchy |
| `definitions` | Empty | Typed operations and locations for inspection |
| `source-map` | Optional `files` map of labels to digests | Version 1 source map |
| `modules` | Optional `files` and `hints` | Local module views with checked names |
| `flat` | Optional `prefix` | Flattened design view |
| `wrap` | One-module v2 circuit with imported instances | `construction` format, `linked` and `generated` MLIR, source `files` |
| `synth` | Empty | Synthesized module |
| `rtl.verilog` | Optional `extra_args` array | SystemVerilog text |
| `rtl.arcilator-input` | Empty | Prepared MLIR for Arcilator |
| `plan` | `backend` and `target`, optional `abi`, `options` and `model_id` | RHDP v1 bytes |
| `build-model` | `backend` and `target`, optional `cache`, `debug`, `files` and `options` | UTF-8 model directory |

The typed export targets are `firrtl`, `firrtl_mlir`, `hw_mlir`,
`object_model`, `verilog_mlir`, `system_verilog`, `formal` and `bmc`.
`hw_mlir` retains property, verification and temporal operations.
`object_model` resolves hardware paths using final Verilog names and
elaborates the public OM classes in the MLIR module. `verilog_mlir` prepares
that module for an external RTL emitter, including the lowering of
sampled history into clocked state. A bounded check returns
`passed`, `bound` and `checks`. Each check includes the test name,
verdict and exact tool output. A solver error or a missing assertion
is a diagnostic. A passing result only covers the requested bound.

Pass zero bytes for entries marked Empty. Structured requests take JSON,
including the literal `{}` for `capabilities`. Optional fields are members of
a JSON object. Frontends should use these documented operations. Worker protocols, temporary paths and compiler-internal
commands may change independently.

## Saved models

Treat a model with executable code as a native library. Checksums detect
changes and cannot establish trust. Supply an immutable, trusted model
directory with the expected target and backend. Pass the trusted engine
library for `interpreter`, `jit` and `compiler`. Pass an empty library
path for `verilator` or `arcilator`. Each session owns a simulator on
one thread. Sessions may run independently.

Choose a common target **before** building a model for more than one
client. The manifest records the exact target string. The C example uses
`native` for local replay by default. For Ruby, pass the receiving Ruby's
`RUBY_PLATFORM` to both `build-model` and `circtio_session_open`.
The [C client](test/session.c) accepts this as its optional last argument
and prints the resulting model directory for the second client. Follow the
[C build instructions](README.md#run-the-c-examples) and set `INTERPRETER`
to the absolute path of the Rust interpreter library.

~~~sh
target=$(ruby -e 'print RUBY_PLATFORM')
model=$(target/session "$CIRCT_HOST_BIN" interpreter "$INTERPRETER" "$target")
ruby -rcirct -e 'CIRCT::Session.open(CIRCT::Model.load(ARGV.fetch(0))) { |s| s.poke(:d, 42).step(:clk).expect(:q, 42) }' "$model"
~~~

Submit `run` on the session handle with a [batch of events](https://github.com/circtio/circt-contracts/blob/main/schemas/events.schema.json).

~~~json
[{"poke":["d",42]},{"step":["clk"]},{"expect":["q",42]},{"peek":"q"}]
~~~

For an eight-bit register this returns `["42"]`. Peek results are decimal
strings to preserve wide values. `step` drives all named clocks low,
evaluates, then drives them high and commits together. `evaluate`,
`commit` and `reset` can also be submitted separately. Stop at the first
error. Earlier events keep their effects.

A model manifest lists the capabilities of the underlying runtime. The
shared session exposes the event operations above. Use the runtime API
or the Ruby session for waveform tracing.

## Regenerate the header

~~~sh
cargo install cbindgen --version 0.29.2 --locked
cbindgen --config crates/circt-capi/cbindgen.toml \
  --crate circt-capi --output include/circtio.h
~~~
