//! One request per invocation. Keep libLLVM and every upstream handle out of
//! the client process and keep the conversion libraries out of the reader.
#![forbid(unsafe_code)]
mod fields;
use circt_mlir::{Context, Module, Result};
use std::io::{self, Read, Write};
use std::process::ExitCode;

pub fn run(name: &str, dispatch: impl FnOnce(&[String], Vec<u8>) -> Result<Vec<u8>>) -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--circtio-protocol"] {
        println!("{name} 1");
        return ExitCode::SUCCESS;
    }
    if args.is_empty() {
        return ExitCode::from(2);
    }
    let mut input = Vec::new();

    if let Err(error) = io::stdin().read_to_end(&mut input) {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    if args[0] == "link-wrapper" && wrapper_offset(&args, input.len()).is_none() {
        return ExitCode::from(2);
    }
    let result = dispatch(&args, input).and_then(|bytes| {
        io::stdout()
            .lock()
            .write_all(&bytes)
            .map_err(|e| e.to_string())
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

pub fn worker(args: &[String], input: Vec<u8>) -> Result<Vec<u8>> {
    if args == ["quote-firrtl"] {
        let quoted = fields::quote_fields(input);
        Context::new()?.parse(quoted.clone())?;
        return Ok(quoted);
    }
    let scalar = args == ["lower-firrtl", "--scalar-ports"];
    if !scalar && args != ["lower-firrtl"] {
        return Err("Unknown CIRCT worker operation".into());
    }
    Context::new()?
        .parse(fields::quote_fields(input))?
        .lower_firrtl_with_ports(scalar)
}

pub fn import(args: &[String], input: Vec<u8>) -> Result<Vec<u8>> {
    match args[0].as_str() {
        "lower-scf" => Context::new()?.parse(input)?.lower_scf(),
        "materialize-initializers" => Context::new()?
            .parse(input)?
            .materialize_initializers_in(args.get(1).map(String::as_str)),
        _ => read(args, input),
    }
}

fn wrapper_offset(args: &[String], length: usize) -> Option<usize> {
    let offset = match args {
        [_, offset] => offset,
        [_, offset, flag] if flag == "--emit-bytecode" => offset,
        _ => return None,
    };
    offset.parse().ok().filter(|&n| n > 0 && n < length)
}

pub fn read(args: &[String], input: Vec<u8>) -> Result<Vec<u8>> {
    let ctx = Context::new()?;
    if args[0] == "link-wrapper" {
        let n = wrapper_offset(args, input.len()).ok_or("Invalid wrapper offset")?;
        let mut source = input;
        let wrapper = source.split_off(n);
        let module = ctx.parse(source)?;
        return if args.len() == 3 {
            module.link_wrapper_bytecode(wrapper)
        } else {
            module.link_wrapper(wrapper)
        };
    }
    let module: Module<'_> = ctx.parse(input)?;
    match args[0].as_str() {
        "inspect" => module.inspect(),
        "lower-processes" => module.lower_processes(),
        "resolve-signals" => module.resolve_signals(&args[1..]),
        "attach-presets" => module.attach_presets(),
        "arc-presets" => module.arc_presets(),
        "verilog-presets" => module.verilog_presets(),
        "hw-summary" => module.hw_summary(),
        "stub-modules" => module.stub_modules(&args[1..]),
        "tap-ports" => module.tap_ports(&args[1..]),
        "verilator-ports" => module.verilator_ports(&args[1..]),
        "firrtl-attributes" if args == ["firrtl-attributes", "--emit-bytecode"] => {
            module.firrtl_attributes_bytecode()
        }
        "firrtl-attributes" => module.firrtl_attributes(),
        "inspect-source" => module.inspect_source(false),
        "inspect-source-modules" => module.inspect_source(true),
        "project" | "synth-input" => module.project(&args[1..], args[0] == "synth-input"),
        "export-modules" => module.export_modules(),
        _ => Err("Unknown CIRCT host operation".into()),
    }
}
