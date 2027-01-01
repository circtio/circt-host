//! FIRRTL copies a register's attributes to *every* lowered field.
//! Materialize preset aggregates as scalar registers so distinct fields
//! keep their own power-on data, widths, and reset values.
use super::*;
use serde_json::json;

pub(super) struct Cell<'a> {
    pub name: String,
    pub selector: String,
    pub ty: &'a Type,
    pub data: &'a str,
}

impl Cell<'_> {
    pub fn annotate(&self, target: &str, annotations: &mut Vec<serde_json::Value>) -> Result<()> {
        let bits = match self.ty {
            Type::Uint { width: Some(width) } | Type::Sint { width: Some(width) } => *width,
            Type::Bool => 1,
            _ => return Err(format!("Invalid preset type for {}", self.name)),
        };
        self.ty.literal(self.data)?;
        let signal = format!("{target}>{}", self.name);
        let value = crate::common::wrap(crate::common::integer(self.data)?, bits)?;
        let description = format!("circt_rb_preset_v1_{bits}_{value:x}");
        annotations.push(json!({"class":"firrtl.transforms.DontTouchAnnotation","target":signal}));
        annotations.push(
            json!({"class":"firrtl.AttributeAnnotation","target":signal,"description":description}),
        );
        Ok(())
    }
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
