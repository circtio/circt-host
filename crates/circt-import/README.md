# Native import and raising

The `circt-import` crate manages isolated readers and compilation. The
[`circt-raise` crate](../circt-raise/src/lib.rs) recovers hardware from
typed facts. Neither crate loads a Ruby runtime. A client can ask for a
source plan to print editable code, or compile directly to executable HW
MLIR. These are different operations because lowering discards generator
structure, source types and control flow.

## Using Rust

Follow the [host build](../../README.md#build-a-design) to put the pinned
CIRCT binaries on `PATH` and set `CIRCT_HOST_BIN` to the worker directory.
Source-level Verilog additionally needs
`pyslang==10.0.0` in `CIRCT_SLANG_PYTHON` or `python3`. VHDL synthesis
uses `ghdl`. FIRRTL, direct Verilog compilation and hardware MLIR
inspection need no Python packages. The examples below run from the
`circt-host` root and use [Word](tests/word.sv), a configurable inverter.
Use the local `circt-core` crate with its default `import` feature.

```rust
use circt_core::{builder::Circuit, import, raise, Context, Input};

fn main() -> Result<(), String> {
    let bin = std::env::var_os("CIRCT_HOST_BIN").ok_or("Missing worker directory")?;
    let ctx = Context::new(bin);
    let path = std::path::PathBuf::from("crates/circt-import/tests/word.sv");
    let source = import::read_verilog(&ctx.tools, &import::VerilogRequest {
        path: path.clone(),
        top: "Word".into(),
        parameters: [("WIDTH".into(), 7.into())].into_iter().collect(),
        ..Default::default()
    })?;
    assert_eq!(source["metadata"]["modules"]["Word"]["configuration"], "reusable");
    assert_eq!(source["modules"]["Word"]["ports"][0][2], "WIDTH");

    let output = import::compile_verilog(&ctx.tools, &import::CompileRequest {
        path,
        top: Some("Word".into()),
        tool_args: vec!["-GWIDTH=7".into()],
        ..Default::default()
    })?;
    let design = output.design(&ctx.tools)?;
    let modules = design.local_modules()?;
    for module in &modules {
        let plan = raise::hw::raise(module)?;
        assert!(plan.missing_outputs.is_empty());
    }
    let circuit = Circuit::new(design.top(), modules);
    let rebuilt = ctx.compile(Input::Builder(circuit), None, false)?;
    assert_eq!(rebuilt.interface()[0].width, 7);
    Ok(())
}
```

## From a C client

Use [ABI 1](../../ABI.md) to create a context and check `capabilities`
with `{}`. The following JSON blocks are payloads for `circtio_request`.
Check the status before decoding each reply and release every nonzero
handle. Use integer-aware JSON readers for wide constants. Builder
bit patterns are decimal strings. For inspection requests with an
`mlir` input, encode the MLIR text or bytecode in standard base64.

### Preserve generator structure

Send `import.verilog` to the context.

```json
{"path":"crates/circt-import/tests/word.sv","top":"Word","parameters":{"WIDTH":7}}
```

The reply has a `top` string, a `modules` map of source plans and a
`metadata.modules` map keyed by the same names. `metadata.modules.Word`
records `configuration: "reusable"`, declared default 4 and effective
width 7. `modules.Word.ports` contains `["in","d","WIDTH",false]`
(direction, name, width, signed). `behavior.y` selects a zero-based
entry in `nodes`. Each node starts with its operator and width, followed
by operands. Here `["~","WIDTH",1]` inverts node 1, the input `d`.
To inspect both readers first, send the same request to
`import.verilog_facts` and pass its entire reply to `raise.verilog`.

For an elaborated circuit, send `import.firrtl` to the context.

```json
{"text":"FIRRTL version 5.1.0\ncircuit Pass:\n  public module Pass:\n    input a: UInt<7>\n    output y: UInt<7>\n    connect y, a\n"}
```

The reply uses the same outer maps. `metadata.modules.Pass.configuration`
is `"fixed"`. This plan uses port objects and an `expressions` array.
`modules.Pass.combinational.y` is 0, indexing `{"signal":"a"}`.

A language printer consumes these source-specific plans to preserve
parameters, types and control flow in editable code. Run that language's
frontend to compile the edits. Neither report is a construction batch.

### Rebuild a fixed configuration

Send `import.compile_verilog` to the context with the same width.

```json
{"path":"crates/circt-import/tests/word.sv","top":"Word","tool_args":["-GWIDTH=7"]}
```

1. The reply contains `mlir`, `top`, `files` and `provenance`. Pass the
   decoded UTF-8 `mlir` text and `top` to `circtio_compile` with
   `CIRCTIO_MLIR`. For FIRRTL, compile the original text with
   `CIRCTIO_FIRRTL` instead.
2. Request `modules` on the **design** with an empty payload. The reply
   is an array of typed builder modules. Edit this array for the fixed
   design. Both ports of `Word` now have numeric width 7.
3. To recover printable hardware structure, request `raise.hw` on the
   **context** with a `module` field containing one of the module objects.
   Check `missing_outputs`. To get the modules and plans together from
   saved hardware, send `import.hw` with `top` set to `"Word"` and `mlir`
   set to the base64-encoded bytecode. Pair `modules[i]` with `plans[i]`.
4. Serialize only `top` and the `modules` array as a
   [construction batch](https://github.com/circtio/circt-contracts/blob/main/schemas/construction.schema.json).
   Pass the batch to `circtio_compile` with `CIRCTIO_BUILDER` to get a
   new design. The `build` context request returns FIRRTL for inspection.

Check both designs with the [session example](../../test/session.c).
Request `build-model` with `{"backend":"interpreter","target":"native"}`
on each design. Open each returned directory with `circtio_session_open`,
the same target and backend, and the trusted interpreter library. Send
`run` to each session. Both seven-bit inverters should return `["122"]`.

```json
[{"poke":["d",5]},"evaluate",{"expect":["y",122]},{"peek":"y"}]
```

## Choosing an operation

| Rust entry point | Request name | Input and result |
| --- | --- | --- |
| `read_verilog` | `import.verilog` | A `VerilogRequest` with `path` and `top` returns a source plan and provenance. Optional fields are `include_dirs`, `defines`, `parameters`, `bindings` and `source_root`. |
| `extract_verilog` | `import.verilog_facts` | The same request returns the independent Slang facts, Moore summary and input settings for inspection or replay with `raise.verilog`. |
| `read_firrtl` | `import.firrtl` | A `FirrtlRequest` with FIRRTL or CHIRRTL `text`, optional `path` and optional `top` returns an elaborated source plan. |
| `inspect_source`, `inspect_source_modules` | `import.inspect_source`, `import.inspect_source_modules` | Pre-lowering `mlir` returns the operation tree or a compact module inventory. `raise.source_modules` also summarizes an existing `root` tree. |
| `read_hw` | `import.hw` | Verified hardware `mlir` and optional `top` return `modules` and corresponding source `plans`. |
| `compile_verilog`, `compile_mixed` | `import.compile_verilog`, `import.compile_mixed` | A `CompileRequest` with `path` and optional `top`, `out_dir`, `tool_args` and `wired_or` returns normalized `mlir`, `top`, source `files` and `provenance`. |
| `mixed::resolve`, `mixed::stage` | `import.mixed_config`, `import.mixed` | Resolve or stage a mixed-language source tree using `manifest` or `input`, `out_dir` and optional `top`. |

Keep clients and plan formats on the same compiler release. Expression IDs are
local to one module, and SSA identities are local to one inspection.
Keep the complete report together when saving or replaying facts.

Verilog compilation keeps declared bit ports as bits across hierarchy.
Sequential logic still converts a one-bit edge signal to a clock inside
the module. This avoids an automatic clock-port inference error on
wide instances such as the ao486 CPU. Use `--infer-clock-ports` in
`tool_args` to request CIRCT's port conversion for designs that require it.

## What survives raising

* [SystemVerilog](../circt-raise/src/verilog/mod.rs) uses the same
  defines, includes and overrides for two independent readers. The
  embedded [Python adapter](python/slang.py) extracts typed Slang facts.
  Rust compares the interfaces, instances, process locations and event
  controls with Moore, resolves parameters and reconstructs assignments,
  memory accesses, clocked state and supported latches. A mismatch fails
  the import. When Moore locates multiple processes at the same generate
  block, the importer checks that an event or write falls inside the
  corresponding Slang procedure. Independent combinational processes may
  drive disjoint slices of a packed word. Each process must assign all of
  its bits on every path. Case arms preserve first-match priority even
  for overlapping wildcards and long generated tables.
  Simple width parameters remain editable. An elaborated
  specialization records its effective `parameters`, `configuration` and,
  where relevant, `fixed_reason`. Generate selections, derived dimensions
  and parameter uses that cannot be generalized retain the selected
  configuration. The two-state subset records `startup_unknown` for
  uninitialized state. It rejects X/Z-dependent logic, incomplete event
  lists and open inputs without an explicit integer `Module.port` binding.
* [FIRRTL](../circt-raise/src/firrtl/mod.rs) uses `firtool --parse-only`,
  CHIRRTL lowering and width and reset inference. Rust recovers typed
  bundles, vectors, signed operations, conditional connections, registers,
  memories, hierarchy and source locations. Elaborated Chisel has a fixed
  configuration. Parameter overrides, unsupported declarations and
  missing tops are errors. `raise.firrtl` accepts a pre-inspected `root`.
* [Hardware](../circt-raise/src/hw/mod.rs) operates on the same
  `circt_builder::Module` graph used by the builder. `raise.hw` accepts
  a `module` and optional `hints` for port directions and register resets.
  Plans recover clocked next values, reset guards, memory channels,
  structural connections, temporary wires and missing drivers.
  `generated` expressions extend the original arena. Strict clients should
  reject `missing_outputs`. A hardware graph cannot recover generator
  parameters erased before lowering.

Direct compilation runs Moore through the pinned HW lowering, preserving
explicit startup assignments through register inference. The shared
backend normalizes LLHD and records the passes. The pinned Moore reader
can drop an initializer written on an ANSI output declaration such as
`output reg q = 1'b1`. Direct compilation rejects an omitted initializer
when the typed output variable points at that declaration in the primary
source file. This check cannot cover every include, macro expansion or
remapped location. Use `read_verilog` for source raising to retain the
Slang initializer, or write `initial q = 1'b1` for direct compilation.

For mixed inputs the compiler takes a version 1 YAML or JSON manifest or discovers sources
near an input file. GHDL analyzes libraries and specializes selected
entities before Verilog compilation. A caller-supplied output directory
retains the staged sources and frontend MLIR. Without it the staging
directory is temporary, and provenance paths describe that build.

## Verification

Run `cargo test -p circt-import -p circt-raise` for tool-free checks.
With the pinned tools, worker directory and Slang environment set, run
`cargo test -p circt-import -- --ignored` for the subprocess tests. These
cover typed Chisel import, reusable Verilog parameters, startup-state
preservation, mixed staging and verified bytecode recovery.
