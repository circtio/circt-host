//! Decode frontend-independent stub directives before calling the worker.
use super::{Result, Toolchain};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Stub {
    Name(String),
    Spec {
        #[serde(alias = "module")]
        name: String,
        #[serde(default)]
        outputs: BTreeMap<String, Value>,
    },
}

fn nonempty<'a>(s: &'a str, label: &str) -> Result<&'a str> {
    let value = s.trim();
    if value.is_empty() {
        Err(format!("Stub {label} cannot be empty"))
    } else {
        Ok(value)
    }
}

fn output(value: &Value) -> Result<(String, String)> {
    let literal = |v: &Value| match v {
        Value::Number(n) if n.is_i64() || n.is_u64() => Ok(("value".into(), n.to_string())),
        Value::Bool(b) => Ok(("value".into(), u8::from(*b).to_string())),
        _ => Err("Stub literal override must be an integer or boolean".into()),
    };
    let signal = |s: &str| Ok(("signal".into(), nonempty(s, "input name")?.to_owned()));
    match value {
        Value::String(s) => signal(s),
        Value::Object(o) if o.len() == 1 => match o.iter().next() {
            Some((key, Value::String(s))) if matches!(key.as_str(), "input" | "signal") => {
                signal(s)
            }
            Some((key, v)) if matches!(key.as_str(), "const" | "value") => literal(v),
            _ => Err(format!("Unsupported stub override {value}")),
        },
        _ => literal(value),
    }
}

pub(super) fn apply(tools: &Toolchain, input: &str, stubs: &[Stub]) -> Result<String> {
    let mut args = Vec::<String>::new();
    for stub in stubs {
        let (name, outputs) = match stub {
            Stub::Name(name) => (name, None),
            Stub::Spec { name, outputs } => (name, Some(outputs)),
        };
        args.push(nonempty(name, "module name")?.to_owned());
        args.push(outputs.map_or(0, |o| o.len()).to_string());
        for (port, value) in outputs.into_iter().flatten() {
            let (kind, datum) = output(value)?;
            args.extend([nonempty(port, "output name")?.to_owned(), kind, datum]);
        }
    }
    let text = tools.host("stub-modules", &args, input.as_bytes())?;
    String::from_utf8(text).map_err(|_| "Invalid UTF-8 in stubbed MLIR".into())
}
