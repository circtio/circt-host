//! Source map v1. Paths in source locations are labels only. A hint may
//! name an existing mux after its operation, identity and files are verified.
use crate::{design::*, names};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
enum Source {
    Operation(String),
    Alias(String),
    Empty,
}

type Edges = Vec<(String, Source)>;
impl Design {
    pub fn source_map(&self, files: &Map<String, Value>) -> Res<Value> {
        let mut operations = Map::new();
        for name in &self.order {
            let def = &self.definitions[name];
            // CSE can leave a single operation feeding several outputs. Keep
            // every assignment in the map without changing storage identity.
            let mut sites: HashMap<u32, Vec<&Origin>> = HashMap::new();
            if let Some(out) = def.operations.iter().find(|op| op.name == "hw.output") {
                for (&id, spans) in out.operands.iter().zip(&def.output_origins) {
                    sites.entry(id).or_default().extend(spans);
                }
            }
            for (i, op) in def.operations.iter().enumerate() {
                let assignments = match op.results.as_slice() {
                    [result] => sites.get(&result.id),
                    _ => None,
                };
                let mut seen = HashSet::new();
                let origins = op
                    .origins
                    .iter()
                    .chain(assignments.into_iter().flatten().copied())
                    .filter(|o| o.file != "<stdin>" && seen.insert(*o))
                    .collect::<Vec<_>>();
                let results = op
                    .results
                    .iter()
                    .map(|r| (r.id, &r.ty, r.width))
                    .collect::<Vec<_>>();
                operations.insert(format!("{name}/{i}"),json!({"kind":op.name,"operands":op.operands,"results":results,"origins":origins}));
            }
        }
        let mut edges = IndexMap::new();
        let mut forwards = HashMap::new();
        let (scopes, _) = names::scopes(&self.definitions, self.top(), "", false)?;
        // A stack keeps closure traversal independent of the process stack.
        let mut pending = vec![(Some(0), Edges::new())];
        while let Some((index, pins)) = pending.pop() {
            edges.extend(pins);
            let Some(index) = index else { continue };
            let scope = &scopes[index];
            let name = &scope.module;
            let def = &self.definitions[name];
            let mut ids: HashMap<u32, Source> = def
                .inputs()
                .enumerate()
                .map(|(i, p)| (i as u32, Source::Alias(scope.labels[&p.name].clone())))
                .collect();
            for (i, op) in def.operations.iter().enumerate() {
                if let Some(child) = scope.children.get(&i).map(|&j| &scopes[j]) {
                    for (port, res) in self.definitions[&child.module].outputs().zip(&op.results) {
                        ids.insert(res.id, Source::Alias(child.labels[&port.name].clone()));
                    }
                    continue;
                }
                let source = Source::Operation(format!("{name}/{i}"));
                for result in &op.results {
                    ids.insert(result.id, source.clone());
                }
                for label in [scope.storage.get(&i), scope.probes.get(&i)]
                    .into_iter()
                    .flatten()
                {
                    edges.insert(scope.labels[label].clone(), source.clone());
                }
            }
            let resolve = |id: &u32| ids.get(id).cloned().unwrap_or(Source::Empty);
            if let Some(out) = def.operations.iter().find(|op| op.name == "hw.output") {
                let mut pins = Vec::with_capacity(out.operands.len());
                for (i, (p, id)) in def.outputs().zip(&out.operands).enumerate() {
                    let label = scope.labels[&p.name].clone();
                    let source = resolve(id);
                    // A direct input or a child output can be forwarded without
                    // a producing op in this module. Describe that operand of
                    // hw.output separately, retaining the upstream alias.
                    if matches!(source, Source::Alias(_)) {
                        let origins = def
                            .output_origins
                            .get(i)
                            .into_iter()
                            .flatten()
                            .filter(|site| site.file != "<stdin>")
                            .collect::<Vec<_>>();
                        if !origins.is_empty() {
                            let key = format!("{name}/output/{i}");
                            operations.entry(key.clone()).or_insert_with(|| json!({
                                "kind": "hw.output", "operands": [id], "results": [], "origins": origins
                            }));
                            forwards.insert(label.clone(), key);
                        }
                    }
                    pins.push((label, source));
                }
                pending.push((None, pins));
            }
            for (&op, &j) in scope.children.iter().rev() {
                let child = &scopes[j];
                let pins = self.definitions[&child.module]
                    .inputs()
                    .zip(&def.operations[op].operands)
                    .map(|(p, id)| (child.labels[&p.name].clone(), resolve(id)))
                    .collect();
                pending.push((Some(j), pins));
            }
        }
        // Resolve aliases after indexing, including forward references and
        // closed loops. Mark visited aliases empty to stop cycles.
        for i in 0..edges.len() {
            if !matches!(edges[i], Source::Alias(_)) {
                continue;
            }
            let mut path = Vec::new();
            let mut cursor = i;
            let source = loop {
                if !matches!(edges[cursor], Source::Alias(_)) {
                    break edges[cursor].clone();
                }
                let Source::Alias(target) = std::mem::replace(&mut edges[cursor], Source::Empty)
                else {
                    unreachable!()
                };
                path.push(cursor);
                let Some(next) = edges.get_index_of(&target) else {
                    break Source::Empty;
                };
                cursor = next;
            };
            for k in path {
                edges[k] = source.clone();
            }
        }
        let signals = edges
            .into_iter()
            .map(|(name, s)| {
                let mut list = match s {
                    Source::Operation(id) => vec![Value::String(id)],
                    _ => Vec::new(),
                };
                if let Some(id) = forwards.remove(&name) {
                    list.push(Value::String(id));
                }
                (name, Value::Array(list))
            })
            .collect::<Map<String, Value>>();
        Ok(
            json!({"version":1,"fingerprint":digest(self.bytecode()),"top":self.top(),"files":files,"operations":operations,"signals":signals}),
        )
    }
}

pub fn verified_names(current: &Value, map: &Value) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Some(hints) = map.get("hints").and_then(Value::as_array) else {
        return names;
    };
    if !map["operations"].is_object()
        || !["version", "fingerprint", "top", "files"]
            .iter()
            .all(|k| map[*k] == current[*k])
    {
        return names;
    }
    let mut seen = HashSet::new();
    for hint in hints {
        let Some(id) = hint.get("operation").and_then(Value::as_str) else {
            continue;
        };
        if !seen.insert(id) {
            names.remove(id);
            continue;
        }
        let op = &current["operations"][id];
        if op["kind"] != "comb.mux" || map["operations"][id] != *op {
            continue;
        }
        let Some(name) = hint["name"].as_str() else {
            continue;
        };
        if name.is_empty()
            || name.len() > 128
            || !name.as_bytes()[0].is_ascii_lowercase()
            || !name
                .bytes()
                .all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == b'_')
        {
            continue;
        }
        if matches!(
            name,
            "if" | "then"
                | "else"
                | "end"
                | "class"
                | "module"
                | "def"
                | "do"
                | "while"
                | "return"
                | "true"
                | "false"
                | "nil"
                | "self"
        ) {
            continue;
        }
        names.insert(id.to_owned(), name.to_owned());
    }
    names
}
