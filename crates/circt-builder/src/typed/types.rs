//! Types are structural. A missing integer width requests FIRRTL inference.
//! A zero-width UInt is distinct from a missing width.
use super::{field_name, Result};
use crate::MAX_WIDTH;
use num_bigint::Sign;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
    #[serde(default)]
    pub flip: bool,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Type {
    Probe {
        element: Box<Type>,
        #[serde(default)]
        writable: bool,
        layer: Option<String>,
    },
    Const {
        element: Box<Type>,
    },
    Uint {
        width: Option<u32>,
    },
    Sint {
        width: Option<u32>,
    },
    Bool,
    Clock,
    Reset,
    AsyncReset,
    Analog {
        width: u32,
    },
    Vec {
        length: u32,
        element: Box<Type>,
    },
    Bundle {
        fields: Vec<Field>,
    },
}

impl Type {
    pub(super) fn render(&self) -> Result<String> {
        use Type::*;
        let width = |name: &str, w: Option<u32>| -> Result<String> {
            match w {
                None => Ok(name.to_owned()),
                Some(0) if name != "UInt" => Err(format!("Invalid zero width for {name}")),
                Some(n) if n <= MAX_WIDTH => Ok(format!("{name}<{n}>")),
                Some(n) => Err(format!("Excessive {name} width {n}")),
            }
        };
        match self {
            Uint { width: w } => width("UInt", *w),
            Sint { width: w } => width("SInt", *w),
            Analog { width: w } => width("Analog", Some(*w)),
            Bool => Ok("UInt<1>".into()),
            Probe {
                element,
                writable,
                layer,
            } => {
                let kind = if *writable { "RWProbe" } else { "Probe" };
                let color = if let Some(name) = layer {
                    format!(", {}", super::extensions::layer_name(name)?)
                } else {
                    String::new()
                };
                Ok(format!("{kind}<{}{color}>", element.render()?))
            }
            Const { element } => Ok(format!("const {}", element.render()?)),
            Clock => Ok("Clock".into()),
            Reset => Ok("Reset".into()),
            AsyncReset => Ok("AsyncReset".into()),
            Vec { length, element } => Ok(format!("{}[{length}]", element.render()?)),
            Bundle { fields } => {
                let mut names = HashSet::new();
                let mut parts = vec![];
                for field in fields {
                    let name = field_name(&field.name)?;
                    if !names.insert(&field.name) {
                        return Err(format!("Duplicate field {name}"));
                    }
                    parts.push(format!(
                        "{}{name}: {}",
                        if field.flip { "flip " } else { "" },
                        field.ty.render()?
                    ));
                }
                Ok(format!("{{ {} }}", parts.join(", ")))
            }
        }
    }

    pub(super) fn literal(&self, raw: &str) -> Result<String> {
        let ty = self.render()?;
        let (signed, width) = match self {
            Self::Uint { width } => (false, *width),
            Self::Sint { width } => (true, *width),
            Self::Bool => (false, Some(1)),
            _ => return Err(format!("Not an integer type: {ty}")),
        };
        if !signed {
            if let Ok(word) = raw.parse::<u64>() {
                if width.is_some_and(|bits| bits < 64 && word >= (1_u64 << bits)) {
                    return Err(format!("Literal {word} does not fit {ty}"));
                }
                return Ok(format!("{ty}({word})"));
            }
        }
        let value = crate::common::integer(raw)?;
        let negative = value.sign() == Sign::Minus;
        let magnitude = if negative {
            (!&value).bits()
        } else {
            value.bits()
        };
        if (!signed && negative)
            || width.is_some_and(|w| magnitude + u64::from(signed) > u64::from(w))
        {
            return Err(format!("Literal {value} does not fit {ty}"));
        }
        Ok(format!("{ty}({value})"))
    }
}
