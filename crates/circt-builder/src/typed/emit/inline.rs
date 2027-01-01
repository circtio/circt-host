//! Keep small, single-use primitives inline. Count dependencies on the graph
//! rather than printed text: a shared DAG cannot grow exponentially and even
//! very deep expressions are emitted by an iterative item walk.
use super::*;

// Bound both the amount of text copied at each step and the nesting depth
// handed to the FIRRTL parser.
pub(super) const MAX_BYTES: usize = 512;

#[derive(Default)]
pub(super) struct Uses(Vec<u8>);

impl Uses {
    pub(super) fn single(&self, id: Id) -> bool {
        self.0.get(id) == Some(&1)
    }

    fn add(&mut self, id: Id) {
        // The ordinary value walk reports invalid and forward references
        // with item IDs and locations. Do not index untrusted IDs here.
        if let Some(n) = self.0.get_mut(id) {
            *n = n.saturating_add(1);
        }
    }

    fn mark_all(&mut self, ids: &[Id]) {
        for &id in ids {
            self.add(id);
        }
    }

    fn statements(&mut self, body: &[Statement]) {
        use Action::*;
        for stmt in body {
            match &stmt.action {
                Connect { dst, src } | Define { dst, src } => self.mark_all(&[*dst, *src]),
                Invalidate { dst } => self.add(*dst),
                When {
                    cond,
                    then,
                    otherwise,
                } => {
                    self.add(*cond);
                    self.statements(then);
                    self.statements(otherwise);
                }
                Layer { body, .. } => self.statements(body),
                Attach { args } => self.mark_all(args),
                Force {
                    probe,
                    clock,
                    enable,
                    ..
                }
                | Release {
                    probe,
                    clock,
                    enable,
                } => {
                    self.add(*probe);
                    self.mark_all(clock.as_slice());
                    self.mark_all(enable.as_slice());
                    if let Force { value, .. } = stmt.action {
                        self.add(value);
                    }
                }
                Verify {
                    clock,
                    enable,
                    predicate,
                    args,
                    file_args,
                    ..
                } => {
                    self.mark_all(&[*clock, *enable]);
                    self.mark_all(predicate.as_slice());
                    self.mark_all(args);
                    self.mark_all(file_args);
                }
            }
        }
    }

    pub(super) fn count(module: &Module) -> Self {
        use Operation::*;
        let mut uses = Uses(vec![0; module.items.len()]);
        for item in &module.items {
            match &item.operation {
                Input { .. }
                | Output { .. }
                | Wire { .. }
                | Instance { .. }
                | Choice { .. }
                | Literal { .. }
                | Memory { .. } => (),
                Prim { args, .. } | Intrinsic { args, .. } => uses.mark_all(args),
                Node { arg, .. }
                | Probe { arg, .. }
                | ReadProbe { arg }
                | DomainCast { arg, .. } => uses.add(*arg),
                // Selectors require a reference as their base and may be
                // reused at many sinks. Keep computed indices named too.
                Field { arg, .. } | At { arg, .. } => uses.mark_all(&[*arg, *arg]),
                Index { arg, by } => uses.mark_all(&[*arg, *arg, *by, *by]),
                Reg {
                    clock, reset, init, ..
                } => {
                    uses.add(*clock);
                    uses.mark_all(reset.as_slice());
                    uses.mark_all(init.as_slice());
                }
                Read {
                    addr,
                    enable,
                    clock,
                    ..
                }
                | Write {
                    addr,
                    enable,
                    clock,
                    ..
                } => {
                    uses.mark_all(&[*addr, *enable, *clock]);
                    if let Write { data, .. } = item.operation {
                        uses.add(data);
                    }
                }
                // Nested regions capture outer item IDs and introduce a
                // separate numbering scope. Keep their captures named.
                Contract { .. } => return Uses::default(),
            }
        }
        uses.statements(&module.body);
        uses
    }
}

pub(super) fn reserved(items: &[Item]) -> HashSet<String> {
    use Operation::*;
    items
        .iter()
        .filter_map(|item| match &item.operation {
            Input { name, .. }
            | Output { name, .. }
            | Wire { name, .. }
            | Reg { name, .. }
            | Memory { name, .. }
            | Instance { name, .. }
            | Choice { name, .. }
            | Node { name, .. }
            | Contract { name, .. }
                if name.starts_with("_circt_") =>
            {
                Some(name.clone())
            }
            _ => None,
        })
        .collect()
}
