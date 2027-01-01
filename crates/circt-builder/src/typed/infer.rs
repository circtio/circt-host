//! FIRRTL requires known widths on public ports before the inference pass.
//! Propagate only constraints needed at that boundary. Leave internal widths,
//! reset inference and connection legality to the FIRRTL compiler.
use super::*;
use std::collections::HashMap;

impl Type {
    fn width(&self) -> Option<u32> {
        match self {
            Self::Uint { width } | Self::Sint { width } => *width,
            Self::Clock | Self::Reset | Self::AsyncReset | Self::Bool => Some(1),
            Self::Analog { width } => Some(*width),
            Self::Const { element } | Self::Probe { element, .. } => element.width(),
            Self::Vec { length, element } => element.width()?.checked_mul(*length),
            Self::Bundle { fields } => fields
                .iter()
                .try_fold(0_u32, |w, f| w.checked_add(f.ty.width()?)),
        }
    }
    fn int(width: u32, signed: bool) -> Self {
        let width = Some(width);
        if signed {
            Self::Sint { width }
        } else {
            Self::Uint { width }
        }
    }
    fn primitive(name: &str, args: &[&Type], params: &[u32]) -> Option<Self> {
        let signed = matches!(args.first()?, Self::Sint { .. });
        let a = args.first()?.width()?;
        let b = || args.get(1)?.width();
        let n = || params.first().copied();
        let (w, sign) = match name {
            "eq" | "neq" | "lt" | "leq" | "gt" | "geq" | "andr" | "orr" | "xorr" => {
                return Some(Self::Bool)
            }
            "asClock" => return Some(Self::Clock),
            "asAsyncReset" => return Some(Self::AsyncReset),
            "mux" => {
                let mut out = (*args.get(1)?).clone();
                out.widen(args.get(2)?, None);
                return Some(out);
            }
            "add" | "sub" => (a.max(b()?).checked_add(1)?, signed),
            "add_wrap" | "sub_wrap" => (a.max(b()?), signed),
            "mul" => (a.checked_add(b()?)?, signed),
            "div" => (a.checked_add(u32::from(signed))?, signed),
            "rem" => (a.min(b()?), signed),
            "and" | "or" | "xor" => (a.max(b()?), false),
            "asUInt" | "not" => (a, false),
            "asSInt" => (a, true),
            "neg" => (a.checked_add(1)?, true),
            "cvt" => (a.checked_add(u32::from(!signed))?, true),
            "cat" => (a.checked_add(b()?)?, false),
            "dshl" => (a.checked_add(1u32.checked_shl(b()?)? - 1)?, signed),
            "shl" => (a.checked_add(n()?)?, signed),
            "shr" => (a.saturating_sub(n()?).max(u32::from(signed)), signed),
            "dshr" | "dshlw" => (a, signed),
            "pad" => (a.max(n()?), signed),
            "head" => (n()?, false),
            "tail" => (a.checked_sub(n()?)?, false),
            "bits" => (n()?.checked_sub(*params.get(1)?)?.checked_add(1)?, false),
            _ => return None,
        };
        Some(Self::int(w, sign))
    }

    // The original declaration fixes explicitly sized fields. Only the
    // unspecified leaves receive the maximum width of all their drivers.
    fn widen(&mut self, src: &Type, declared: Option<&Type>) {
        match (self, src) {
            (Self::Bundle { fields }, Self::Bundle { fields: rhs }) => {
                for field in fields {
                    if let Some(r) = rhs.iter().find(|f| f.name == field.name) {
                        field
                            .ty
                            .widen(&r.ty, declared.and_then(|ty| ty.field(&field.name)));
                    }
                }
            }
            (Self::Vec { element, .. }, Self::Vec { element: rhs, .. }) => {
                element.widen(rhs, declared.and_then(Self::element))
            }
            (Self::Uint { width } | Self::Sint { width }, rhs)
                if declared.and_then(Self::width).is_none() =>
            {
                *width = (*width).max(rhs.width())
            }
            _ => {}
        }
    }

    fn element(&self) -> Option<&Type> {
        if let Self::Vec { element, .. } = self {
            Some(element)
        } else {
            None
        }
    }
    fn field(&self, name: &str) -> Option<&Type> {
        if let Self::Bundle { fields } = self {
            fields.iter().find(|f| f.name == name).map(|f| &f.ty)
        } else {
            None
        }
    }
}

impl Operation {
    fn declared(&self) -> Option<&Type> {
        match self {
            Self::Input { r#type, .. }
            | Self::Output { r#type, .. }
            | Self::Reg { r#type, .. }
            | Self::Wire { r#type, .. } => Some(r#type),
            _ => None,
        }
    }

    fn infer(&self, types: &[Option<Type>], interfaces: &HashMap<String, Type>) -> Option<Type> {
        let at = |i: &Id| types.get(*i)?.as_ref();
        match self {
            Self::Literal { r#type, value } if r#type.width().is_none() => {
                let n = crate::common::integer(value).ok()?;
                let signed = matches!(r#type, Type::Sint { .. });
                let w = if n.sign() == num_bigint::Sign::Minus {
                    (!n).bits()
                } else {
                    n.bits()
                };
                Some(Type::int(
                    (u32::try_from(w).ok()? + u32::from(signed)).max(1),
                    signed,
                ))
            }
            Self::Literal { r#type, .. } | Self::Memory { r#type, .. } => Some(r#type.clone()),
            Self::Read { memory, .. } => at(memory).cloned(),
            Self::Instance { module, .. } | Self::Choice { module, .. } => {
                interfaces.get(module).cloned()
            }
            Self::Contract { arg, .. } => at(arg).cloned(),
            Self::Intrinsic { r#type, .. } => r#type.clone(),
            Self::Probe { arg, writable } => Some(Type::Probe {
                element: Box::new(at(arg)?.clone()),
                writable: *writable,
                layer: None,
            }),
            Self::ReadProbe { arg } => match at(arg)? {
                Type::Probe { element, .. } => Some((**element).clone()),
                _ => None,
            },
            Self::Field { arg, name } => at(arg)?.field(name).cloned(),
            Self::At { arg, .. } | Self::Index { arg, .. } => at(arg)?.element().cloned(),
            Self::Node { arg, .. } | Self::DomainCast { arg, .. } => at(arg).cloned(),
            Self::Prim {
                name, args, params, ..
            } => Type::primitive(
                name,
                &args.iter().map(at).collect::<Option<Vec<_>>>()?,
                params,
            ),
            _ => self.declared().cloned(),
        }
    }
}

fn constrain(items: &[Item], types: &mut [Option<Type>], mut dst: Id, src: Id) -> Result<bool> {
    let Some(Some(value)) = types.get(src) else {
        return Ok(false);
    };
    let source = value.clone();
    let mut path = vec![];
    loop {
        match items.get(dst).map(|item| &item.operation) {
            Some(Operation::At { arg, .. } | Operation::Index { arg, .. }) if *arg < dst => {
                path.push(None);
                dst = *arg;
            }
            Some(Operation::Field { arg, name }) if *arg < dst => {
                path.push(Some(name));
                dst = *arg;
            }
            _ => break,
        }
    }
    let Some(mut decl) = items.get(dst).and_then(|v| v.operation.declared()) else {
        return Ok(false);
    };
    if decl.width().is_some() {
        return Ok(false);
    }
    let mut ty = types[dst].as_mut().ok_or("Missing destination type")?;
    for field in path.iter().rev() {
        match (field, ty) {
            (Some(name), Type::Bundle { fields }) => {
                decl = decl.field(name).ok_or("Unknown destination field")?;
                ty = &mut fields
                    .iter_mut()
                    .find(|f| f.name == **name)
                    .ok_or("Unknown field")?
                    .ty;
            }
            (None, Type::Vec { element, .. }) => {
                ty = element;
                decl = decl.element().ok_or("Expected vector")?;
            }
            _ => return Err("Invalid aggregate destination".into()),
        }
    }
    let previous = ty.clone();
    ty.widen(&source, Some(decl));
    Ok(previous != *ty)
}

fn drivers(body: &[Statement], edges: &mut Vec<(Id, Id)>) {
    for stmt in body {
        match &stmt.action {
            Action::Connect { dst, src } => edges.push((*dst, *src)),
            Action::Layer { body, .. } => drivers(body, edges),
            Action::When {
                then, otherwise, ..
            } => {
                drivers(then, edges);
                drivers(otherwise, edges)
            }
            _ => {}
        }
    }
}

impl Module {
    fn infer_types(&self, interfaces: &HashMap<String, Type>) -> Result<Vec<Option<Type>>> {
        let mut types = Vec::with_capacity(self.items.len());
        let mut edges = vec![];
        for (i, item) in self.items.iter().enumerate() {
            types.push(item.operation.infer(&types, interfaces));
            if let Operation::Reg {
                init: Some(src), ..
            } = item.operation
            {
                edges.push((i, src))
            }
        }
        drivers(&self.body, &mut edges);
        for pass in 0..=self.items.len() {
            let mut changed = false;
            for (dst, src) in &edges {
                changed |= constrain(&self.items, &mut types, *dst, *src)?;
            }
            if !changed {
                break;
            }
            if pass == self.items.len() {
                return Err(format!("{}: width constraints do not converge", self.name));
            }
            for (i, item) in self.items.iter().enumerate() {
                if item.operation.declared().is_none() {
                    types[i] = item.operation.infer(&types[..i], interfaces);
                }
            }
        }
        Ok(types)
    }

    pub(super) fn infer(
        &mut self,
        interfaces: &mut HashMap<String, Type>,
        public: bool,
    ) -> Result<()> {
        // A fully sized graph needs no transient copy of the type of
        // every intermediate or of each instance's complete port bundle.
        let needs_inference = self
            .items
            .iter()
            .filter_map(|i| i.operation.declared())
            .any(|ty| ty.width().is_none());
        let mut types = if needs_inference {
            self.infer_types(interfaces)?
        } else {
            Vec::new()
        };
        let mut fields = Vec::new();
        for (i, item) in self.items.iter_mut().enumerate() {
            let flip = matches!(item.operation, Operation::Input { .. });
            if let Operation::Output { name, r#type } | Operation::Input { name, r#type } =
                &mut item.operation
            {
                let ty = if needs_inference {
                    let ty = types[i].take().ok_or("Missing port type")?;
                    if public && ty.width().is_none() {
                        return Err(format!(
                            "{}.{}: unable to infer public port width",
                            self.name, name
                        ));
                    }
                    if ty.width().is_some() {
                        *r#type = ty.clone();
                    }
                    ty
                } else {
                    r#type.clone()
                };
                fields.push(Field {
                    name: name.clone(),
                    ty,
                    flip,
                });
            }
        }
        interfaces.insert(self.name.clone(), Type::Bundle { fields });
        Ok(())
    }
}
