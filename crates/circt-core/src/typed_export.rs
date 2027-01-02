//! Explicit export targets that retain non-portable verification and
//! object-model information. These are separate from HW model projection.
use super::*;
use serde::Deserialize;
use std::process::Command;

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Target {
    Firrtl,
    FirrtlMlir,
    HwMlir,
    ObjectModel,
    SystemVerilog,
    VerilogMlir,
    Formal,
    Bmc,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    circuit: builder::Circuit,
    target: Target,
    bound: Option<u32>,
}

fn run(tool: &str, args: &[&str], input: &str) -> Result<String, String> {
    let binary = Toolchain::tool(tool)?;
    let result = Toolchain::run(Command::new(binary).args(args), input.as_bytes())?;
    String::from_utf8(result).map_err(|e| e.to_string())
}

fn dynamic_log(body: &[builder::Statement]) -> bool {
    use builder::Action;
    body.iter().any(|s| match &s.action {
        Action::Verify { file_args, .. } => !file_args.is_empty(),
        Action::Layer { body, .. } => dynamic_log(body),
        Action::When {
            then, otherwise, ..
        } => dynamic_log(then) || dynamic_log(otherwise),
        _ => false,
    })
}

pub(super) fn export(tools: &Toolchain, value: Value) -> Result<Value, String> {
    let Request {
        circuit,
        target,
        bound,
    } = serde_json::from_value(value).map_err(|e| format!("Invalid typed export: {e}"))?;
    let top = circuit.top.clone();
    // This firtool release can fold a shared $sformatf into an invalid
    // sv.bpassign of !hw.string. Keep repeated dynamic file expressions
    // independent across both lowering stages. Ordinary RTL is unaffected.
    let keep_strings = matches!(
        target,
        Target::SystemVerilog | Target::VerilogMlir | Target::ObjectModel
    ) && circuit.modules.iter().any(|m| dynamic_log(&m.body));
    let generated = circuit.emit()?;
    // Restore bindings, ROM images and power-on data in the same worker
    // used by compilation and replay, before any RTL or formal lowering.
    let latches = !generated.latches.is_empty();
    let metadata = generated.firrtl.contains("circt_rb_");
    let past = generated.firrtl.contains("intrinsic(circt_ltl_past");
    let format = match target {
        Target::Firrtl => "--parse-only",
        Target::FirrtlMlir => "--ir-fir",
        Target::HwMlir
        | Target::ObjectModel
        | Target::Formal
        | Target::Bmc
        | Target::VerilogMlir => "--ir-hw",
        Target::SystemVerilog if metadata || past || latches => "--ir-hw",
        Target::SystemVerilog => "--verilog",
    };
    let mut flags = vec![
        "--format=fir",
        format,
        "--mlir-disable-threading",
        "--preserve-aggregate=1d-vec",
        "--scalarize-public-modules",
        "--scalarize-internal-modules",
        "--scalarize-ext-modules",
        "--domain-mode=infer-all",
        "--mlir-print-debuginfo",
        "--disable-all-randomization",
        "-o",
        "-",
        "-",
    ];
    if keep_strings {
        flags.push("--disable-opt");
    }
    let mut output = if latches && format == "--ir-hw" {
        let design = Design::from_firrtl(tools, &generated.firrtl, Some(&top), true)?;
        String::from_utf8(design.mlir().to_vec()).map_err(|e| e.to_string())?
    } else {
        run("firtool", &flags, &generated.firrtl)?
    };
    if metadata && format == "--ir-hw" {
        let bytes = tools.restore_firrtl_attributes(output.as_bytes())?;
        let bytes = if matches!(
            target,
            Target::SystemVerilog | Target::VerilogMlir | Target::ObjectModel
        ) {
            tools.verilog_presets(&bytes)?.unwrap_or(bytes)
        } else {
            bytes
        };
        output = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    }
    if past && format == "--ir-hw" && target != Target::HwMlir {
        // The pinned SV emitter can print an empty operand for ltl.past.
        // Sample the input on its own clock before either formal or SV
        // conversion, preserving the original source locations.
        let mut passes = vec![
            "--lower-ltl-to-core",
            "--lower-seq-shiftreg",
            "--canonicalize",
            "--mlir-print-debuginfo",
            "--mlir-disable-threading",
        ];
        if !keep_strings {
            passes.push("--cse");
        }
        output = run("circt-opt", &passes, &output)?;
    }
    if matches!(target, Target::SystemVerilog | Target::ObjectModel) && format == "--ir-hw" {
        // Physical paths (including SRAM instances) need the final Verilog
        // identifiers. Keep the IR until the object model has been resolved.
        let mut flags = vec![
            "--format=mlir",
            if target == Target::ObjectModel {
                "--ir-verilog"
            } else {
                "--verilog"
            },
            "--mlir-disable-threading",
            "--disable-all-randomization",
            "-o",
            "-",
            "-",
        ];
        if keep_strings {
            flags.push("--disable-opt");
        }
        output = run("firtool", &flags, &output)?;
    }
    match target {
        Target::Firrtl => output = generated.firrtl,
        Target::ObjectModel => {
            output = run(
                "circt-opt",
                &[
                    "--om-freeze-paths",
                    "--om-elaborate-object=all-public-classes",
                    "--mlir-disable-threading",
                ],
                &output,
            )?;
        }
        Target::Formal | Target::Bmc => {
            output = run(
                "circt-opt",
                &[
                    "--strip-om",
                    "--lower-contracts",
                    "--mlir-disable-threading",
                ],
                &output,
            )?;
            if target == Target::Bmc {
                let bound = bound
                    .filter(|n| *n > 0)
                    .ok_or("Expected a positive BMC bound")?;
                return check(&top, &output, bound);
            }
        }
        _ => (),
    }
    Ok(json!({"text":output,"files":generated.files,"top":top}))
}

// circt-bmc exits successfully for both SAT and UNSAT. Accept only its
// explicit verdicts. A tool error or a missing assertion is not a proof.
fn verdict(text: &str) -> Result<bool, String> {
    match text.trim_end().lines().last() {
        Some("Bound reached with no violations!") => Ok(true),
        Some("Assertion can be violated!") => Ok(false),
        _ => Err(format!("No conclusive BMC verdict: {text}")),
    }
}

fn check(top: &str, mlir: &str, bound: u32) -> Result<Value, String> {
    let mut tests: Vec<&str> = mlir
        .lines()
        .filter_map(|line| {
            line.trim_start()
                .strip_prefix("verif.formal @")?
                .split_ascii_whitespace()
                .next()
        })
        .collect();
    if !mlir.lines().any(|l| {
        l.trim_start().starts_with("verif.assert ")
            || l.trim_start().starts_with("verif.clocked_assert ")
    }) {
        return Err("A bounded check requires an assertion or contract guarantee".into());
    }
    if tests.is_empty() {
        tests.push(top);
    }
    let mut checks = Vec::new();
    let mut passed = true;
    for test in tests {
        let text = run(
            "circt-bmc",
            &[
                "--run",
                "--flatten-modules",
                &format!("--module={test}"),
                "-b",
                &bound.to_string(),
                "-",
            ],
            mlir,
        )?;
        let ok = verdict(&text)?;
        checks.push(json!({"test":test,"passed":ok,"output":text}));
        passed &= ok;
    }
    Ok(json!({"passed":passed,"bound":bound,"checks":checks}))
}

#[cfg(test)]
mod tests {
    use super::verdict;
    #[test]
    fn distinguish_bound_counterexample_and_missing_result() {
        assert!(verdict("Bound reached with no violations!\n").unwrap());
        assert!(
            !verdict("counterexample for Demo:\ncycle 0:\nAssertion can be violated!\n").unwrap()
        );
        assert!(verdict("unexpected or truncated solver output").is_err());
    }
}
