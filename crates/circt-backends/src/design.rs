//! Immutable design state and typed, checked decoding of the worker protocol.
use crate::tools::{Toolchain, BYTECODE, RELEASE};
use indexmap::IndexMap;
use num_bigint::BigInt;
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub const PROFILE: &str = "hw-comb-seq-1";
pub type Definitions = IndexMap<String, Definition>;
pub(crate) type Res<T> = Result<T, String>;
#[derive(Debug, Serialize, Clone)]
pub struct Port {
    pub name: String,
    pub direction: &'static str,
    #[serde(rename = "type")]
    pub ty: String,
    pub width: u32,
}
#[derive(Debug, Serialize)]
pub struct ResultInfo {
    pub id: u32,
    #[serde(rename = "type")]
    pub ty: String,
    pub width: u32,
    pub depth: u32,
    pub element_width: u32,
    pub mask_width: u32,
}
#[derive(Debug, Serialize, PartialEq, Eq, Hash)]
pub struct Origin {
    pub file: String,
    pub name: String,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
}
#[derive(Debug, Serialize)]
pub struct Operation {
    pub name: String,
    pub location: String,
    pub origins: Vec<Origin>,
    pub attributes: Map<String, Value>,
    pub operands: Vec<u32>,
    pub results: Vec<ResultInfo>,
    pub regions: u32,
}
impl Operation {
    pub fn attribute(&self, key: &str) -> Res<&str> {
        self.attributes
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| self.error(&format!("missing {key}")))
    }
    pub fn number(&self, key: &str) -> Res<u32> {
        self.attribute(key)?
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| self.error(&format!("invalid {key}")))
    }
    pub fn error(&self, reason: &str) -> String {
        format!("{} at {} ({reason})", self.name, self.location)
    }
    pub fn output(&self) -> Res<&ResultInfo> {
        self.results
            .first()
            .ok_or_else(|| self.error("missing result"))
    }
    pub fn is_register(&self) -> bool {
        matches!(
            self.name.as_str(),
            "seq.firreg" | "seq.compreg" | "seq.compreg.ce"
        )
    }
}

#[derive(Debug, Serialize)]
pub struct Definition {
    pub kind: String,
    pub location: String,
    pub attributes: Map<String, Value>,
    pub ports: Vec<Port>,
    pub operations: Vec<Operation>,
    #[serde(skip)]
    pub(crate) output_origins: Vec<Vec<Origin>>,
}
impl Definition {
    pub fn inputs(&self) -> impl Iterator<Item = &Port> {
        self.ports.iter().filter(|p| p.direction == "in")
    }
    pub fn outputs(&self) -> impl Iterator<Item = &Port> {
        self.ports.iter().filter(|p| p.direction == "out")
    }
    pub fn instances(&self) -> impl Iterator<Item = (usize, &Operation)> {
        self.operations
            .iter()
            .enumerate()
            .filter(|(_, op)| op.name == "hw.instance")
    }
    pub fn is_external(&self) -> bool {
        self.kind != "hw.module"
    }
    pub fn name(&self) -> &str {
        self.attributes["sym_name"]
            .as_str()
            .expect("checked module name")
    }
}

/// Zero-copy framing. Never reserve an allocation using an unchecked length.
struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Res<&[u8]> {
        let (v, left) = self.0.split_at_checked(n).ok_or("Truncated CIRCT record")?;
        self.0 = left;
        Ok(v)
    }
    fn u32(&mut self) -> Res<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn text(&mut self) -> Res<String> {
        let size = self.u32()? as usize;
        String::from_utf8(self.take(size)?.to_owned())
            .map_err(|_| "Invalid CIRCT UTF-8".to_string())
    }
    fn list<T>(&mut self, mut f: impl FnMut(&mut Self) -> Res<T>) -> Res<Vec<T>> {
        let n = self.u32()? as usize;
        if n > self.0.len() / 4 {
            return Err("Invalid CIRCT record count".into());
        }
        let mut items = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            items.push(f(self)?)
        }
        Ok(items)
    }
    fn attrs(&mut self) -> Res<Map<String, Value>> {
        self.list(|s| {
            let key = s.text()?;
            let value = match s.u32()? {
                0 => Value::String(s.text()?),
                1 => Value::Array(s.list(|i| Ok(Value::String(i.text()?)))?),
                2 => Value::Array(s.list(|i| Ok(Value::from(i.u32()?)))?),
                3 => Value::Object(
                    s.list(|i| {
                        let name = i.text()?;
                        let width = i.u32()?;
                        let raw = i.text()?;
                        let value = if raw.is_empty() {
                            Value::Null
                        } else if let Ok(v) = integer(&raw, width) {
                            serde_json::from_str(&v.to_string()).map_err(|e| e.to_string())?
                        } else {
                            Value::String(raw)
                        };
                        Ok((name, value))
                    })?
                    .into_iter()
                    .collect(),
                ),
                _ => return Err("Unknown CIRCT attribute encoding".into()),
            };
            Ok((key, value))
        })
        .map(|attrs| attrs.into_iter().collect())
    }
    fn origins(&mut self) -> Res<Vec<Origin>> {
        self.list(|s| {
            Ok(Origin {
                file: s.text()?,
                name: s.text()?,
                line: s.u32()?,
                column: s.u32()?,
                end_line: s.u32()?,
                end_column: s.u32()?,
            })
        })
    }
    fn op(&mut self) -> Res<Operation> {
        Ok(Operation {
            name: self.text()?,
            location: self.text()?,
            origins: self.origins()?,
            attributes: self.attrs()?,
            operands: self.list(Self::u32)?,
            results: self.list(|s| {
                Ok(ResultInfo {
                    id: s.u32()?,
                    ty: s.text()?,
                    width: s.u32()?,
                    depth: s.u32()?,
                    element_width: s.u32()?,
                    mask_width: s.u32()?,
                })
            })?,
            regions: self.u32()?,
        })
    }
    fn module(&mut self) -> Res<Definition> {
        let kind = self.text()?;
        let location = self.text()?;
        let attributes = self.attrs()?;
        let mut ports = Vec::new();
        for direction in ["in", "out"] {
            ports.extend(self.list(|s| {
                Ok(Port {
                    name: s.text()?,
                    direction,
                    ty: s.text()?,
                    width: s.u32()?,
                })
            })?);
        }
        let output_origins = self.list(Self::origins)?;
        if !output_origins.is_empty()
            && output_origins.len() != ports.iter().filter(|p| p.direction == "out").count()
        {
            return Err("Inconsistent HW output location count".into());
        }
        Ok(Definition {
            output_origins,
            kind,
            location,
            attributes,
            ports,
            operations: self.list(Self::op)?,
        })
    }
}

pub(crate) fn integer(attr: &str, width: u32) -> Res<BigInt> {
    let token = attr.split_whitespace().next().ok_or("Missing integer")?;
    let raw = token.strip_prefix('-').unwrap_or(token);
    let mut n = match raw {
        "true" => 1.into(),
        "false" => 0.into(),
        _ => if let Some(hex) = raw.strip_prefix("0x") {
            BigInt::parse_bytes(hex.as_bytes(), 16)
        } else {
            BigInt::parse_bytes(raw.as_bytes(), 10)
        }
        .ok_or_else(|| format!("Invalid integer {attr}"))?,
    };
    if token.starts_with('-') {
        n = -n
    }
    if width > 0 && (n.sign() == num_bigint::Sign::Minus || n.bits() > u64::from(width)) {
        if width > 1 << 26 {
            return Err("Oversized bit width".into());
        }
        n &= (BigInt::from(1) << width) - 1u8;
    }
    Ok(n)
}

pub fn read_definitions(records: &[u8]) -> Res<Definitions> {
    let mut reader = Reader(records);
    if reader.text()? != "RHDL-CAPI-5" {
        return Err("Incompatible CIRCT host".into());
    }
    let mut defs = Definitions::new();
    for module in reader.list(Reader::module)? {
        let name = module
            .attributes
            .get("sym_name")
            .and_then(Value::as_str)
            .ok_or("Missing CIRCT symbol name")?
            .to_owned();
        if defs.insert(name.clone(), module).is_some() {
            return Err(format!("Duplicate CIRCT module {name}"));
        }
    }
    if !reader.0.is_empty() {
        return Err("Trailing CIRCT data".into());
    }
    Ok(defs)
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn fingerprint(source: &[u8], bytes: &[u8]) -> String {
    format!(
        "{:x}",
        Sha256::new()
            .chain_update(RELEASE)
            .chain_update(digest(source))
            .chain_update(bytes)
            .finalize()
    )
}

fn declared_top(fir: &str) -> Option<&str> {
    for line in fir.lines() {
        let Some(after) = line.trim_start().strip_prefix("circuit") else {
            continue;
        };
        if !after.starts_with(char::is_whitespace) {
            continue;
        }
        let word = after.trim_start();
        if let Some(name) = word.strip_prefix('`') {
            return name.split_once('`').map(|p| p.0);
        }
        return word.split([':', ' ', '\t']).next();
    }
    None
}

fn select(defs: &Definitions, top: Option<&str>) -> Res<Vec<String>> {
    let root = if let Some(name) = top.filter(|n| !n.is_empty()) {
        if !defs.contains_key(name) {
            return Err(format!("Unknown CIRCT top {name}"));
        }
        name
    } else {
        let used = defs
            .values()
            .flat_map(Definition::instances)
            .map(|(_, op)| op.attribute("moduleName"))
            .collect::<Res<HashSet<_>>>()?;
        let mut roots = defs
            .values()
            .filter(|d| !d.is_external() && !used.contains(d.name()))
            .map(Definition::name)
            .collect::<Vec<_>>();
        if roots.len() != 1 {
            roots.sort_unstable();
            return Err(format!(
                "Expected a single top module, candidates [{}]",
                roots.join(", ")
            ));
        }
        roots[0]
    };
    let mut order = Vec::new();
    let mut open = HashSet::new();
    let mut done = HashSet::new();
    let mut work = vec![(root, false)];
    while let Some((name, finish)) = work.pop() {
        if finish {
            open.remove(name);
            done.insert(name);
            order.push(name.to_owned());
            continue;
        }
        if done.contains(name) {
            continue;
        }
        if !open.insert(name) {
            return Err(format!("Recursive CIRCT instance at {name}"));
        }
        let module = defs
            .get(name)
            .ok_or_else(|| format!("Unresolved CIRCT module {name}"))?;
        work.push((name, true));
        for op in module
            .operations
            .iter()
            .rev()
            .filter(|op| op.name == "hw.instance")
        {
            work.push((op.attribute("moduleName")?, false))
        }
    }
    Ok(order)
}

#[derive(Debug)]
pub struct Design {
    pub(crate) definitions: Definitions,
    pub(crate) order: Vec<String>,
    bytecode: Vec<u8>,
    source: Vec<u8>,
    firrtl: Option<String>,
    fingerprint: String,
    tools: Toolchain,
}
impl Design {
    pub fn from_firrtl(
        tools: &Toolchain,
        input: &str,
        top: Option<&str>,
        allow_latches: bool,
    ) -> Res<Self> {
        let hw = tools.lower(input.as_bytes(), allow_latches)?;
        let mut design = Self::from_mlir(
            tools,
            &hw,
            top.filter(|v| !v.is_empty())
                .or_else(|| declared_top(input)),
        )?;
        design.firrtl = Some(input.into());
        if allow_latches {
            design.validate_latches()?;
        }
        Ok(design)
    }
    pub fn from_mlir(tools: &Toolchain, input: &[u8], top: Option<&str>) -> Res<Self> {
        let code = tools.verify(input)?;
        let defs = read_definitions(&tools.host("inspect", &[] as &[&str], &code)?)?;
        let order = select(&defs, top)?;
        let source = if input.starts_with(BYTECODE) {
            tools.host("project", &[] as &[&str], &code)?
        } else {
            input.to_vec()
        };
        Ok(Self {
            definitions: defs,
            order,
            source,
            fingerprint: fingerprint(input, &code),
            bytecode: code,
            firrtl: None,
            tools: tools.clone(),
        })
    }
    pub fn top(&self) -> &str {
        self.order.last().expect("selected root")
    }
    pub fn definitions(&self) -> &Definitions {
        &self.definitions
    }
    pub fn hierarchy(&self) -> &[String] {
        &self.order
    }
    pub fn interface(&self) -> &[Port] {
        &self.definitions[self.top()].ports
    }
    pub fn bytecode(&self) -> &[u8] {
        &self.bytecode
    }
    pub fn mlir(&self) -> &[u8] {
        &self.source
    }
    pub fn firrtl(&self) -> Option<&str> {
        self.firrtl.as_deref()
    }
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    pub fn executable(&self) -> Res<()> {
        if let Some(name) = self
            .order
            .iter()
            .find(|n| self.definitions[*n].is_external())
        {
            return Err(format!("Unbound external modules {name}"));
        }
        Ok(())
    }
    pub fn projected(&self) -> Res<Vec<u8>> {
        if self.definitions.len() == self.order.len() {
            return Ok(self.source.clone());
        }
        self.tools.host("project", &self.order, &self.bytecode)
    }
    pub fn tools(&self) -> &Toolchain {
        &self.tools
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing() {
        let s = b"\x0b\0\0\0RHDL-CAPI-5\0\0\0\0";
        assert!(read_definitions(s).unwrap().is_empty());
        // An older worker lacks the independent output location records.
        assert!(read_definitions(b"\x0b\0\0\0RHDL-CAPI-4\0\0\0\0").is_err());
        for i in 0..s.len() {
            assert!(read_definitions(&s[..i]).is_err())
        }
        assert!(read_definitions(&[&s[..], b"x"].concat()).is_err());
        assert!(read_definitions(&[&s[..s.len() - 4], &[255; 4]].concat()).is_err());
    }
    #[test]
    fn signed_and_masked() {
        assert_eq!(integer("-1 : i8", 8).unwrap(), BigInt::from(255));
        assert_eq!(integer("-1 : si8", 0).unwrap(), BigInt::from(-1));
    }
}
