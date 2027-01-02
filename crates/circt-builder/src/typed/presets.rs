//! FIRRTL copies a register's attributes to *every* lowered field.
//! Materialize preset aggregates as scalar registers so distinct fields
//! keep their own power-on data, widths, and reset values.
use super::*;
use crate::common::{integer, wrap};
use num_bigint::BigUint;

pub(super) struct Cell<'a> {
    pub name: String,
    pub selector: String,
    pub ty: &'a Type,
    pub data: &'a str,
}

fn width(ty: &Type) -> Result<u32> {
    match ty {
        Type::Uint { width: Some(bits) } | Type::Sint { width: Some(bits) } if *bits > 0 => {
            Ok(*bits)
        }
        Type::Bool => Ok(1),
        _ => Err("Expected a sized integer preset".into()),
    }
}

impl Cell<'_> {
    pub fn annotate(&self, target: &str, annotations: &mut Vec<EmittedAnnotation>) -> Result<()> {
        let bits = width(self.ty)?;
        self.ty.literal(self.data)?;
        let value = wrap(integer(self.data)?, bits)?;
        EmittedAnnotation::preserve(
            annotations,
            target,
            &self.name,
            format!("circt_rb_preset_v1_{bits}_{value:x}"),
        )
    }
}

/// A memory image is one immutable little-endian bit string in the HW
/// dialect. Pack limbs in one pass, including words crossing limb boundaries.
pub(super) fn image(ty: &Type, words: &[String]) -> Result<String> {
    let bits = width(ty)?;
    let size = words
        .len()
        .checked_mul(bits as usize)
        .filter(|n| (1..=crate::MAX_WIDTH as usize).contains(n))
        .ok_or("Invalid packed memory image size")?;
    let mut limbs = vec![0u32; size.div_ceil(32)];
    for (i, raw) in words.iter().enumerate() {
        if raw == "0" {
            continue;
        }
        ty.literal(raw)?;
        let value = wrap(integer(raw)?, bits)?;
        let start = i * bits as usize;
        let offset = start / 32;
        let shift = start % 32;
        for (j, limb) in value.iter_u32_digits().enumerate() {
            limbs[offset + j] |= limb << shift;
            if shift != 0 && offset + j + 1 < limbs.len() {
                limbs[offset + j + 1] |= limb >> (32 - shift);
            }
        }
    }
    let value = BigUint::new(limbs);
    Ok(format!("circt_rb_preset_v1_{size}_{value:x}"))
}

pub(super) fn cells<'a>(name: &str, ty: &'a Type, data: &'a [String]) -> Result<Vec<Cell<'a>>> {
    let mut cells = Vec::with_capacity(data.len());
    leaves(name, ty, data, String::new(), &mut cells)?;
    if cells.is_empty() || cells.len() != data.len() {
        return Err(format!("Invalid preset size for {name}"));
    }
    Ok(cells)
}

fn leaves<'a>(
    name: &str,
    ty: &'a Type,
    data: &'a [String],
    selector: String,
    out: &mut Vec<Cell<'a>>,
) -> Result<()> {
    match ty {
        Type::Bundle { fields } if !fields.is_empty() => {
            for f in fields {
                if f.flip {
                    return Err(format!("{name}: flipped register field"));
                }
                leaves(
                    name,
                    &f.ty,
                    data,
                    format!("{selector}.{}", field_name(&f.name)?),
                    out,
                )?;
            }
        }
        Type::Vec { length, element } if *length > 0 => {
            if *length as usize > data.len() {
                return Err(format!("Missing preset elements for {name}"));
            }
            for i in 0..*length {
                leaves(name, element, data, format!("{selector}[{i}]"), out)?;
            }
        }
        Type::Bundle { .. } | Type::Vec { .. } => {
            return Err(format!("Empty preset aggregate {name}"))
        }
        _ => {
            let index = out.len();
            out.push(Cell {
                name: if selector.is_empty() {
                    name.to_owned()
                } else {
                    image_cell(name, index)
                },
                ty,
                selector,
                data: data
                    .get(index)
                    .ok_or_else(|| format!("Missing preset value for {name}"))?,
            });
        }
    }
    Ok(())
}
