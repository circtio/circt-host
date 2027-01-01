//! Whole-word feedback in packed wiring can hide independent bit ranges.
//! Follow only direct aliases, concatenations, slices and resizing. Logic
//! and state remain boundaries for the normal FIRRTL cycle checks.
use crate::common::Result;
use crate::normalize::Adapter;
use crate::{Binding, Direction, Expr, Id, Module, Port, Width};
use indexmap::IndexMap;
use std::collections::HashSet;

pub fn buffer_outputs(module: &Module, ports: &IndexMap<String, Port>) -> IndexMap<String, String> {
    let mut result = IndexMap::new();
    if !module.instances.is_empty()
        || !module.processes.is_empty()
        || !module.memories.is_empty()
        || !module.regs.is_empty()
    {
        return result;
    }
    let mut seen = HashSet::new();
    for a in &module.assigns {
        if !seen.insert(&a.target) {
            result.shift_remove(&a.target);
            continue;
        }
        let Some(Expr::Signal(width, name)) = module.exprs.get(a.expr) else {
            continue;
        };
        if let (Some(src), Some(dst)) = (ports.get(name), ports.get(&a.target)) {
            if src.direction == Direction::In
                && dst.direction == Direction::Out
                && src.width == *width
                && dst.width == *width
            {
                result.insert(a.target.clone(), name.clone());
            }
        }
    }
    result
}

fn buffer_links(e: &mut Adapter<'_>, wires: &mut IndexMap<String, Id>) {
    let mut driven = HashSet::new();
    let mut links = IndexMap::new();
    for instance in &e.m.instances {
        let child = &e.definitions[&instance.module_name];
        for (pin, signal) in &instance.connections {
            let Binding::Signal(name) = signal else {
                continue;
            };
            let output = &child.ports[pin];
            if output.direction != Direction::Out {
                continue;
            }
            if !driven.insert(name) {
                links.shift_remove(name);
                continue;
            }
            let Some(input) = child.buffers.get(pin) else {
                continue;
            };
            let Some(Binding::Signal(source)) = instance.connections.get(input) else {
                continue;
            };
            if e.widths.get(name) == Some(&output.width)
                && e.widths.get(source) == Some(&output.width)
            {
                links.insert(name.clone(), Expr::Signal(output.width, source.clone()));
            }
        }
    }
    for (name, expr) in links {
        wires.insert(name, e.m.expr(expr));
    }
}

fn references(m: &Module, id: Id, wires: &IndexMap<String, Id>) -> HashSet<usize> {
    let mut names = HashSet::new();
    let mut seen = HashSet::new();
    let mut stack = vec![id];
    while let Some(i) = stack.pop() {
        if !seen.insert(i) {
            continue;
        }
        match &m.exprs[i] {
            Expr::Signal(_, name) => {
                if let Some(index) = wires.get_index_of(name) {
                    names.insert(index);
                }
            }
            Expr::Slice(_, source, _) | Expr::Resize(_, source) => stack.push(*source),
            Expr::Concat(_, parts) => stack.extend(parts),
            _ => (),
        }
    }
    names
}

pub fn resolve(e: &mut Adapter<'_>) -> Result<()> {
    if !e.assigns.values().any(|i| {
        matches!(
            &e.m.exprs[*i],
            Expr::Slice(..) | Expr::Resize(..) | Expr::Concat(..)
        )
    }) {
        return Ok(());
    }
    let mut wires = e.assigns.clone();
    buffer_links(e, &mut wires);
    // Strip acyclic wires in linear time, even for long alias chains.
    let mut uses = vec![Vec::new(); wires.len()];
    let mut waiting = vec![0usize; wires.len()];
    let mut ready = Vec::new();
    for (i, &id) in wires.values().enumerate() {
        let sources = references(&e.m, id, &wires);
        if sources.is_empty() {
            ready.push(i);
        }
        waiting[i] = sources.len();
        for source in sources {
            uses[source].push(i);
        }
    }
    while let Some(i) = ready.pop() {
        for &user in &uses[i] {
            waiting[user] -= 1;
            if waiting[user] == 0 {
                ready.push(user);
            }
        }
    }
    let pending: IndexMap<_, _> = wires
        .into_iter()
        .zip(waiting)
        .filter_map(|(pair, n)| (n != 0).then_some(pair))
        .collect();
    for (name, &id) in &pending {
        if !matches!(e.m.exprs[id], Expr::Signal(..)) {
            let replacement = expand(e, &pending, id, e.width(name)?)?;
            e.assigns.insert(name.clone(), replacement);
        }
    }
    Ok(())
}

type Range = (String, Width, Width);
enum Frame {
    Visit(Id, Width, Width),
    Leave(Range),
}

fn expand(e: &mut Adapter<'_>, wires: &IndexMap<String, Id>, root: Id, width: Width) -> Result<Id> {
    let mut path = HashSet::new();
    let mut parts = Vec::new();
    let mut stack = vec![Frame::Visit(root, 0, width)];
    while let Some(frame) = stack.pop() {
        let (id, low, count) = match frame {
            Frame::Leave(key) => {
                path.remove(&key);
                continue;
            }
            Frame::Visit(id, low, count) => (id, low, count),
        };
        let node = e.m.exprs[id].clone();
        let mut available = node.width();
        if let Expr::Signal(_, name) = &node {
            if let Some(bits) = e.widths.get(name) {
                available = available.min(*bits);
            }
        }
        let valid = count.min(available.saturating_sub(low));
        if valid < count {
            parts.push(e.m.expr(Expr::Literal(count - valid, "0".into())));
        }
        if valid == 0 {
            continue;
        }
        match node {
            Expr::Signal(_, name) if wires.contains_key(&name) => {
                let key = (name.clone(), low, valid);
                if !path.insert(key.clone()) {
                    return Err(format!("FIRRTL combinational cycle through {name}[{low}]"));
                }
                stack.push(Frame::Leave(key));
                stack.push(Frame::Visit(wires[&name], low, valid));
            }
            Expr::Resize(_, source) => stack.push(Frame::Visit(source, low, valid)),
            Expr::Slice(_, source, start) => stack.push(Frame::Visit(
                source,
                low.checked_add(start).ok_or("Invalid FIRRTL slice")?,
                valid,
            )),
            Expr::Concat(_, items) => {
                let mut offset = 0;
                for item in items.into_iter().rev() {
                    let end = offset + e.m.exprs[item].width();
                    let start = offset.max(low);
                    let stop = (low + valid).min(end);
                    if start < stop {
                        stack.push(Frame::Visit(item, start - offset, stop - start));
                    }
                    offset = end;
                    if offset >= low + valid {
                        break;
                    }
                }
                let padding = (low + valid).saturating_sub(low.max(offset));
                if padding != 0 {
                    parts.push(e.m.expr(Expr::Literal(padding, "0".into())));
                }
            }
            _ if low == 0 && valid == node.width() => parts.push(id),
            _ => parts.push(e.m.expr(Expr::Slice(valid, id, low))),
        }
    }
    if parts.len() == 1 {
        Ok(parts[0])
    } else {
        Ok(e.m.expr(Expr::Concat(width, parts)))
    }
}
