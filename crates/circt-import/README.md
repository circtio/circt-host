# Native import and raising

The `circt-import` crate manages isolated readers and compilation. The
[`circt-raise` crate](../circt-raise/src/lib.rs) recovers hardware from
typed facts. Neither crate loads a Ruby runtime. A client can ask for a
source plan to print editable code, or compile directly to executable HW
MLIR. These are different operations because lowering discards generator
structure, source types and control flow.

## Using Rust

Build the host workers and put the pinned CIRCT binaries on `PATH`. Set
`CIRCT_HOST_BIN` to the directory containing `circt-host` and
`circt-host-import`. Source-level Verilog additionally needs
`pyslang==10.0.0` in `CIRCT_SLANG_PYTHON` or `python3`. VHDL synthesis
uses `ghdl`. FIRRTL, direct Verilog compilation and hardware MLIR
inspection need no Python packages.

```rust
use circt_import::{compile_verilog, read_verilog, CompileRequest, Toolchain, VerilogRequest};

fn read_word() -> Result<(), String> {
    let bin = std::env::var_os("CIRCT_HOST_BIN").ok_or("Missing worker directory")?;
    let tools = Toolchain::new(bin);
    let path = std::path::PathBuf::from("tests/word.sv");
    let source = read_verilog(&tools, &VerilogRequest {
        path: path.clone(),
        top: "Word".into(),
        ..Default::default()
    })?;
    assert_eq!(source["metadata"]["modules"]["Word"]["configuration"], "reusable");

    let output = compile_verilog(&tools, &CompileRequest {
        path,
        top: Some("Word".into()),
        ..Default::default()
    })?;
    let design = output.design(&tools)?;
    for module in design.local_modules()? {
        let plan = circt_raise::hw::raise(&module)?;
        assert!(plan.missing_outputs.is_empty());
    }
    Ok(())
}
```

The same APIs are re-exported as `circt_core::import` and
`circt_core::raise` with the `import` feature enabled. Errors carry
source locations or compiler diagnostics. The Rust APIs use raw bytes
for text or bytecode. The JSON request interface encodes an `mlir`
input in standard base64 and uses UTF-8 for other text. Use integer-aware
JSON readers for wide constants. The builder model represents bit
patterns as decimal strings.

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

The plan schema is shared within a compiler release. Expression IDs are
local to one module, and SSA identities are local to one inspection.
Keep the complete report together when saving or replaying facts.

## What survives raising

* [SystemVerilog](../circt-raise/src/verilog/mod.rs) uses the same
  defines, includes and overrides for two independent readers. The
  embedded [Python adapter](python/slang.py) extracts typed Slang facts.
  Rust compares the interfaces, instances, process locations and event
  controls with Moore, resolves parameters and reconstructs assignments,
  memory accesses, clocked state and supported latches. A mismatch fails
  the import. Simple width parameters remain editable. An elaborated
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
