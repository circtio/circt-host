//! Pinned Slang AST facts. Node indices are scoped to one canonical body.
//! Syntax children are acyclic. Symbol references can be cyclic.
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    ops::Index,
    path::{Component, Path, PathBuf},
};

pub type Node = usize;

#[derive(Default, Debug, Deserialize, Serialize)]
pub struct Position(pub String, pub u32, pub u32);

impl Position {
    pub fn matches(&self, origin: &crate::source::Origin, root: &Path) -> bool {
        origin.line == self.1
            && (origin.column == 0 || origin.column == self.2)
            && relative(&origin.file, root) == self.0
    }

    pub fn value(&self) -> Value {
        json!({"source":self.0,"line":self.1,"column":self.2})
    }
    pub fn error(&self, msg: impl std::fmt::Display) -> String {
        format!("{}:{}:{}: {msg}", self.0, self.1, self.2)
    }
}

#[derive(Default, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Fact {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated: Option<Box<GeneratedProcedure>>,
    pub position: Position,
    pub children: Vec<Node>,
    pub bits: usize,
    pub signed: bool,
    pub fields: Value,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GeneratedProcedure {
    pub blocks: Vec<Position>,
    pub first: Position,
    pub last: Position,
}

pub fn index(value: &Value) -> Node {
    value.as_u64().unwrap_or(0) as usize
}

impl Fact {
    fn positions(&mut self) -> impl Iterator<Item = &mut Position> {
        std::iter::once(&mut self.position).chain(
            self.generated
                .iter_mut()
                .flat_map(|g| g.blocks.iter_mut().chain([&mut g.first, &mut g.last])),
        )
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }
    pub fn error(&self, msg: impl std::fmt::Display) -> String {
        self.position.error(msg)
    }
    pub fn text(&self, k: &str) -> &str {
        self.fields[k].as_str().unwrap_or("")
    }
    pub fn name(&self) -> &str {
        self.text("name")
    }
    pub fn flag(&self, k: &str) -> bool {
        self.fields[k].as_bool().unwrap_or(false)
    }
    pub fn id(&self, k: &str) -> Node {
        index(&self.fields[k])
    }
    pub fn list(&self, k: &str) -> &[Value] {
        self.fields[k].as_array().map_or(&[], Vec::as_slice)
    }
    pub fn ids(&self, k: &str) -> impl Iterator<Item = Node> + '_ {
        self.list(k).iter().map(index)
    }
    pub fn bounds(&self) -> (i64, i64) {
        let r = &self.fields["bounds"];
        (
            r[0].as_i64().unwrap_or(self.bits as i64 - 1),
            r[1].as_i64().unwrap_or(0),
        )
    }
    pub fn sign_cast(&self) -> bool {
        self.kind == "Call"
            && self.flag("system")
            && matches!(self.text("callee"), "$signed" | "$unsigned")
    }
    pub fn is_data(&self) -> bool {
        matches!(self.kind(), "Variable" | "Net")
    }
    pub fn is_parameter(&self) -> bool {
        matches!(self.kind(), "Parameter" | "EnumValue")
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Body {
    pub path: String,
    pub definition: String,
    pub position: Position,
    pub ports: Vec<Node>,
    pub parameters: Vec<Node>,
    pub symbols: Vec<Node>,
    pub traversal: Vec<Node>,
    pub nodes: Vec<Fact>,
    pub generate: Vec<Value>,
}

impl Index<Node> for Body {
    type Output = Fact;
    fn index(&self, n: Node) -> &Fact {
        &self.nodes[n]
    }
}

impl Body {
    pub fn walk(&self, node: Node) -> impl Iterator<Item = Node> + '_ {
        let mut stack = vec![node];
        std::iter::from_fn(move || {
            let id = stack.pop()?;
            stack.extend(self[id].children.iter().rev());
            Some(id)
        })
    }

    // Check the operands too. A folded expression such as X === X can
    // produce a known value even when its semantics require four states.
    pub fn check_constant(&self, sym: Node, seen: &mut HashSet<Node>) -> Result<()> {
        if !seen.insert(sym) {
            return Ok(());
        }
        let definition = if self[sym].kind() == "Subroutine" {
            self[sym].id("body")
        } else {
            self[sym].id("initializer")
        };
        if definition != 0 {
            self.check_known(definition, seen)?
        }
        Ok(())
    }

    pub fn check_known(&self, root: Node, seen: &mut HashSet<Node>) -> Result<()> {
        for id in self.walk(root) {
            let n = &self[id];
            match n.kind() {
                "IntegerLiteral" | "UnbasedUnsizedIntegerLiteral"
                    if n.text("value") == "unknown" =>
                {
                    return Err(n.error("Four-state X/Z literal in synthesizable logic"))
                }
                "NamedValue" if self[n.id("symbol")].is_parameter() => {
                    let symbol = n.id("symbol");
                    self.check_constant(symbol, seen)?;
                    if self[symbol].text("value") == "unknown" {
                        return Err(n.error("Four-state X/Z parameter"));
                    }
                }
                "Call" if !n.flag("system") => self.check_constant(n.id("subroutine"), seen)?,
                "Call" if n.text("callee") == "$isunknown" => {
                    return Err(n.error("Four-state X/Z test in synthesizable logic"))
                }
                _ => (),
            }
        }
        Ok(())
    }

    pub fn check_generate(&self, root: &Path, seen: &mut HashSet<Node>) -> Result<()> {
        for fact in &self.generate {
            if fact[0] == "symbol" {
                self.check_constant(index(&fact[1]), seen)?;
            } else if fact[0] == "unknown" || (fact[0] == "system" && fact[2] == "$isunknown") {
                let mut pos: Position =
                    serde_json::from_value(fact[1].clone()).map_err(|e| e.to_string())?;
                pos.0 = relative(&pos.0, root);
                return Err(pos.error("Four-state X/Z in generate selection"));
            }
        }
        Ok(())
    }

    // The public facts API also accepts serialized input. Validate references
    // and child traversal up front so a corrupt source graph fails explicitly.
    fn validate(&self) -> Result<()> {
        let len = self.nodes.len();
        let bad = || self.position.error("Invalid Slang node reference");
        if len == 0
            || self
                .ports
                .iter()
                .chain(&self.symbols)
                .chain(&self.traversal)
                .chain(&self.parameters)
                .any(|&n| n == 0 || n >= len)
        {
            return Err(bad());
        }
        for fact in &self.generate {
            if fact[0] == "symbol" && (index(&fact[1]) == 0 || index(&fact[1]) >= len) {
                return Err(bad());
            }
        }
        for n in &self.nodes {
            if (n.bits > circt_projection::MAX_WIDTH as usize && !n.flag("unpacked"))
                || index(&n.fields["element_width"]) > circt_projection::MAX_WIDTH as usize
            {
                return Err(n.error("Source value exceeds CIRCT integer width"));
            }
            if n.children.iter().any(|&c| c >= len || c == 0) {
                return Err(bad());
            }
            let Some(fields) = n.fields.as_object() else {
                continue;
            };
            for (key, value) in fields {
                let valid = match key.as_str() {
                    "symbol" | "internal" | "initializer" | "delay" | "assignment" | "result"
                    | "operand" | "left" | "right" | "selector" | "concat" | "count" | "timing"
                    | "stmt" | "expr" | "default" | "yes" | "no" | "stop" | "iff"
                    | "subroutine" => index(value) < len,
                    "value" if matches!(n.kind(), "ElementSelect" | "RangeSelect") => {
                        index(value) < len
                    }
                    "body" if n.kind != "Instance" => index(value) < len,
                    "parameters" | "arguments" | "aliases" | "variables" | "initializers"
                    | "operands" | "steps" | "list" | "events" => n.ids(key).all(|x| x < len),
                    "connections" => n
                        .list(key)
                        .iter()
                        .all(|p| index(&p[0]) < len && index(&p[1]) < len),
                    "conditions" => n.list(key).iter().all(|p| index(&p[0]) < len),
                    "items" => n.list(key).iter().all(|p| {
                        index(&p[1]) < len
                            && p[0]
                                .as_array()
                                .is_some_and(|a| a.iter().all(|x| index(x) < len))
                    }),
                    _ => true,
                };
                if !valid {
                    return Err(bad());
                }
            }
        }
        let mut state = vec![0; len];
        for id in 1..len {
            if state[id] == 2 {
                continue;
            }
            let mut stack = vec![(id, false)];
            while let Some((n, done)) = stack.pop() {
                if done {
                    state[n] = 2;
                    continue;
                }
                match state[n] {
                    2 => continue,
                    1 => return Err(self[n].error("Cycle in Slang syntax children")),
                    _ => (),
                }
                state[n] = 1;
                stack.push((n, true));
                let fact = &self[n];
                stack.extend(fact.children.iter().map(|&i| (i, false)));
                // Named operands drive expression recovery. A corrupt replay
                // can point one back at its parent even when children are
                // valid. Symbol references are separate and may be cyclic.
                let mut push = |id| {
                    if id != 0 {
                        stack.push((id, false));
                    }
                };
                if let Some(fields) = fact.fields.as_object() {
                    for (key, value) in fields {
                        match key.as_str() {
                            "initializer" | "delay" | "assignment" | "operand" | "left"
                            | "right" | "selector" | "concat" | "count" | "timing" | "stmt"
                            | "expr" | "yes" | "no" | "stop" | "iff" => push(index(value)),
                            "default" if fact.kind == "Case" => push(index(value)),
                            "value" if matches!(fact.kind(), "ElementSelect" | "RangeSelect") => {
                                push(index(value))
                            }
                            "body" if fact.kind != "Instance" => push(index(value)),
                            "initializers" | "operands" | "steps" | "list" | "events" => {
                                fact.ids(key).for_each(&mut push)
                            }
                            "arguments" if fact.kind == "Call" => fact.ids(key).for_each(&mut push),
                            "conditions" => fact.list(key).iter().for_each(|p| push(index(&p[0]))),
                            "items" => {
                                for item in fact.list(key) {
                                    push(index(&item[1]));
                                    if let Some(keys) = item[0].as_array() {
                                        keys.iter().for_each(|k| push(index(k)));
                                    }
                                }
                            }
                            _ => (),
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Design {
    pub bodies: Vec<Body>,
    pub headers: HashMap<String, String>,
}

impl Design {
    pub fn prepare(&mut self, root: &Path) -> Result<()> {
        let mut paths = HashMap::<String, String>::new();
        for body in &mut self.bodies {
            body.validate()?;
            for pos in body
                .nodes
                .iter_mut()
                .skip(1)
                .flat_map(Fact::positions)
                .chain([&mut body.position])
            {
                if let Some(path) = paths.get(&pos.0) {
                    pos.0.clone_from(path);
                } else {
                    let path = relative(&pos.0, root);
                    paths.insert(std::mem::replace(&mut pos.0, path.clone()), path);
                }
            }
        }
        self.headers = std::mem::take(&mut self.headers)
            .into_iter()
            .map(|(file, text)| (relative(&file, root), text))
            .collect();
        Ok(())
    }
}

// Match full paths relative to the same source root. Matching line and
// column alone can associate clocked processes with the wrong include file.
pub fn relative(file: &str, root: &Path) -> String {
    let path = std::path::absolute(file).unwrap_or_else(|_| PathBuf::from(file));
    let mut normalized = PathBuf::new();
    for c in path.components() {
        if matches!(c, Component::ParentDir) {
            normalized.pop();
        } else {
            normalized.push(c);
        }
    }
    let prefix = root
        .components()
        .zip(normalized.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut result = PathBuf::new();
    for _ in root.components().skip(prefix) {
        result.push("..")
    }
    result.extend(normalized.components().skip(prefix));
    result.to_string_lossy().into_owned()
}
