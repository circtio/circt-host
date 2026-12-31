//! Decode the verified worker's little-endian source inspection protocol.
//! Reject truncated input before allocating per-record state.
use circt_raise::source::*;
use num_bigint::{BigInt, Sign};
use serde_json::Value;

type Result<T> = std::result::Result<T, String>;

struct Reader<'a>(&'a [u8]);

pub fn source(data: &[u8]) -> Result<Operation> {
    let mut reader = Reader(data);
    reader.check("CIRCT-SOURCE-1")?;
    let root = reader.operation(0)?;
    reader.end()?;
    Ok(root)
}

pub fn modules(data: &[u8]) -> Result<Modules> {
    let mut reader = Reader(data);
    reader.check("CIRCT-SOURCE-MODULES-1")?;
    let mut summaries = Summaries::default();
    loop {
        let name = reader.string()?;
        if name.is_empty() {
            break;
        }
        summaries.visit(
            &name,
            reader.uint()? as usize,
            &reader.origins()?,
            &reader.attrs(0)?,
            &reader.ports()?,
        )?;
    }
    reader.end()?;
    Ok(summaries.finish())
}

fn nesting(depth: usize) -> Result<()> {
    if depth > 256 {
        return Err("Excessive CIRCT source nesting".into());
    }
    Ok(())
}

impl<'a> Reader<'a> {
    fn check(&mut self, expected: &str) -> Result<()> {
        if self.string()? != expected {
            return Err("Incompatible CIRCT source host".into());
        }
        Ok(())
    }

    fn end(&self) -> Result<()> {
        if !self.0.is_empty() {
            return Err("Trailing CIRCT source data".into());
        }
        Ok(())
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        if count > self.0.len() {
            return Err("Truncated CIRCT source record".into());
        }
        let (chunk, tail) = self.0.split_at(count);
        self.0 = tail;
        Ok(chunk)
    }

    fn uint(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn string(&mut self) -> Result<String> {
        let len = self.uint()? as usize;
        String::from_utf8(self.take(len)?.to_vec())
            .map_err(|_| "Invalid UTF-8 in CIRCT source field".into())
    }

    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let size = self.uint()? as usize;
        if size > self.0.len() / 4 {
            return Err("Invalid CIRCT source record count".into());
        }
        (0..size).map(|_| read(self)).collect()
    }

    fn origins(&mut self) -> Result<Vec<Origin>> {
        self.list(|r| {
            Ok(Origin {
                file: r.string()?,
                name: r.string()?,
                line: r.uint()?,
                column: r.uint()?,
                end_line: r.uint()?,
                end_column: r.uint()?,
            })
        })
    }

    fn attrs(&mut self, depth: usize) -> Result<Attributes> {
        Ok(self
            .list(|r| Ok((r.string()?, r.attr(depth)?)))?
            .into_iter()
            .collect())
    }

    fn attr(&mut self, depth: usize) -> Result<Value> {
        nesting(depth)?;
        match self.uint()? {
            0 => self.string().map(Value::String),
            1 => self.list(|r| r.attr(depth + 1)).map(Value::Array),
            2 => self.attrs(depth + 1).map(Value::Object),
            3 => {
                let signed = self.uint()? == 1;
                let width = self.uint()? as usize;
                let words = self.uint()? as usize;
                if words != width.div_ceil(64) {
                    return Err("Invalid CIRCT source integer width".into());
                }
                let bytes = self.take(words * 8)?;
                let mut n = BigInt::from_bytes_le(Sign::Plus, bytes);
                if signed && width > 0 && n.bit((width - 1) as u64) {
                    n -= BigInt::from(1u8) << width;
                }
                serde_json::from_str(&n.to_string()).map_err(|e| e.to_string())
            }
            4 => self
                .list(|r| Ok(Value::from(r.uint()? as i32)))
                .map(Value::Array),
            _ => Err("Unknown CIRCT source attribute encoding".into()),
        }
    }

    fn ty(&mut self, depth: usize) -> Result<Type> {
        nesting(depth)?;
        let mut ty = Type {
            spelling: self.string()?,
            kind: self.string()?,
            width: self.uint()?.checked_sub(1).map(|w| w as usize),
            ..Default::default()
        };
        match ty.kind.as_str() {
            "bundle" => {
                ty.fields = Some(self.list(|r| {
                    Ok(Field {
                        name: r.string()?,
                        flip: r.uint()? == 1,
                        type_info: r.ty(depth + 1)?,
                    })
                })?)
            }
            "vector" => {
                ty.count = Some(self.uint()? as usize);
                ty.element = Some(Box::new(self.ty(depth + 1)?));
            }
            "moore" => {
                let original = ty.spelling.clone();
                moore_shape(
                    &mut ty,
                    original.strip_prefix("!moore.").unwrap_or(&original),
                    0,
                )?;
            }
            _ => (),
        }
        Ok(ty)
    }

    fn ports(&mut self) -> Result<Vec<Port>> {
        self.list(|r| {
            let name = r.string()?;
            let mut direction = r.string()?;
            let type_info = r.ty(0)?;
            if direction == "in" && type_info.spelling.starts_with("!moore.ref<") {
                direction = "inout".into()
            }
            Ok(Port {
                name,
                direction,
                spelling: type_info.spelling.clone(),
                width: type_info.width,
                type_info,
            })
        })
    }

    fn ssa(&mut self, source: Option<(&str, &[Origin])>) -> Result<Ssa> {
        let id = self.uint()?;
        let type_info = self.ty(0)?;
        let (location, origins) = if let Some((label, spans)) = source {
            (label.to_owned(), spans.to_vec())
        } else {
            (self.string()?, self.origins()?)
        };
        Ok(Ssa {
            id,
            spelling: type_info.spelling.clone(),
            width: type_info.width,
            type_info,
            location,
            origins,
        })
    }

    fn operation(&mut self, depth: usize) -> Result<Operation> {
        nesting(depth)?;
        let name = self.string()?;
        let location = self.string()?;
        let origins = self.origins()?;
        Ok(Operation {
            name,
            attributes: self.attrs(0)?,
            ports: self.ports()?,
            operands: self.list(Self::uint)?,
            results: self.list(|r| r.ssa(Some((&location, &origins))))?,
            successors: self.list(Self::uint)?,
            regions: self.list(|r| {
                Ok(Region {
                    blocks: r.list(|r| {
                        Ok(Block {
                            id: r.uint()?,
                            arguments: r.list(|r| r.ssa(None))?,
                            operations: r.list(|r| r.operation(depth + 1))?,
                        })
                    })?,
                })
            })?,
            location,
            origins,
        })
    }
}

// The pinned Moore C API lacks shape accessors. Parse only canonical fixed
// widths, preserving the original spelling and unknown widths otherwise.
fn moore_shape(ty: &mut Type, spelling: &str, depth: usize) -> Result<()> {
    nesting(depth)?;
    if let Some(inner) = spelling
        .strip_prefix("ref<")
        .and_then(|s| s.strip_suffix('>'))
    {
        return moore_shape(ty, inner, depth + 1);
    }
    if let Some(width) = spelling
        .strip_prefix(['i', 'l'])
        .and_then(|s| s.parse::<usize>().ok())
    {
        ty.width = Some(width);
        ty.four_state = Some(spelling.starts_with('l'));
    } else if let Some((kind, body)) = spelling.strip_suffix('>').and_then(|s| s.split_once('<')) {
        if !matches!(kind, "array" | "uarray") {
            return Ok(());
        }
        let Some((count, element)) = body.split_once(" x ") else {
            return Ok(());
        };
        let Ok(count) = count.parse::<usize>() else {
            return Ok(());
        };
        let mut child = Type {
            spelling: format!("!moore.{element}"),
            kind: "moore".into(),
            ..Default::default()
        };
        moore_shape(&mut child, element, depth + 1)?;
        if let Some(width) = child.width {
            ty.width = Some(
                count
                    .checked_mul(width)
                    .ok_or("Overflow computing Moore array width")?,
            );
            ty.count = Some(count);
            ty.packed = Some(kind == "array");
            ty.four_state = child.four_state;
            ty.element = Some(Box::new(child));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_inspection_records_fail_closed() {
        let mut data = vec![14, 0, 0, 0];
        data.extend_from_slice(b"CIRCT-SOURCE-1");
        data.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(source(&data).unwrap_err().contains("Truncated"));
        assert!(modules(&data).unwrap_err().contains("Incompatible"));
        assert!(Reader(&[0xff; 4]).list(Reader::uint).is_err());
    }

    #[test]
    fn signed_values_above_a_machine_word_keep_all_bits() {
        let bytes: Vec<u8> = [3u32, 1, 81, 2, 1, 0, 65536, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(
            Reader(&bytes).attr(0).unwrap().to_string(),
            "-1208925819614629174706175"
        );
    }
}
