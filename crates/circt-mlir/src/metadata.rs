//! Recover bindings and power-on data from attached annotations after
//! FIRRTL specialization. Printed SSA names and definition order can both
//! change during lowering. Neither participates in matching.
use crate::{bytes, ir::*, rewrite::Rewriter, string, sys::*, Module, Result};
use std::collections::HashMap;

const WIDTH_LIMIT: u32 = 1 << 24; // MLIR IntegerType storage.
const ANNOTATIONS: &str = "sv.attributes";

impl Module<'_> {
    pub fn firrtl_attributes(self) -> Result<Vec<u8>> {
        self.restore_firrtl_attributes()?.project(&[], false)
    }

    /// The pinned C API assembly printer omits HW port locations even
    /// when operation debug info is enabled. Bytecode keeps both intact.
    pub fn firrtl_attributes_bytecode(self) -> Result<Vec<u8>> {
        let restored = self.restore_firrtl_attributes()?;
        restored.verify("Invalid restored FIRRTL metadata")?;
        Ok(restored.bytecode())
    }

    fn restore_firrtl_attributes(self) -> Result<Self> {
        let mut parameters = HashMap::new();
        let mut instances = Vec::new();
        let mut roms = Vec::new();
        for module in definitions(self.op()) {
            for op in std::iter::once(module).chain(module.operations()) {
                if op.is("hw.instance") {
                    instances.push(op);
                }
                let Some(attrs) = op.attr(ANNOTATIONS) else {
                    continue;
                };
                let Ok(attrs) = elements(attrs) else { continue };
                let count = attrs.len();
                let mut keep = Vec::new();
                let mut declarations = Vec::new();
                let mut rom = None;
                // Values that fail validation should report the offending operation.
                let rw = Rewriter::new(op, "FIRRTL");
                for attr in attrs {
                    if !unsafe { svAttrIsASVAttributeAttr(attr) } {
                        keep.push(attr);
                        continue;
                    }
                    let raw = unsafe { bytes(svSVAttributeAttrGetName(attr)) };
                    let Ok(name) = std::str::from_utf8(raw) else {
                        keep.push(attr);
                        continue;
                    };
                    if let Some(data) = name.strip_prefix("circt_rb_preset_v1_") {
                        preset(op, data)?;
                    } else if let Some(data) = name.strip_prefix("circt_rb_param_v1_") {
                        declarations.push(parameter(op, data)?);
                    } else if let Some(data) = name.strip_prefix("circt_rb_rom_v1_") {
                        if data.is_empty() || rom.replace(data.to_owned()).is_some() {
                            return Err(format!(
                                "Invalid FIRRTL ROM annotation at {}",
                                op.location()
                            ));
                        }
                    } else {
                        keep.push(attr);
                    }
                }
                if keep.len() == count {
                    continue;
                }
                if keep.is_empty() {
                    op.remove_attr(ANNOTATIONS);
                } else {
                    op.set_attr(ANNOTATIONS, rw.array(&keep));
                }
                if !declarations.is_empty() {
                    let values = rw.array(&declarations);
                    parameters.insert(op.name("sym_name")?, values);
                    op.set_attr("parameters", values);
                }
                if let Some(name) = rom {
                    if !op.is("hw.wire") {
                        return Err(Rewriter::new(op, "FIRRTL ROM")
                            .error("expected a named constant array"));
                    }
                    roms.push((op, name));
                }
            }
        }
        // firtool emits each formal harness beside the module definitions.
        // Its DUT must receive the same bindings as hardware instantiations.
        let formal_instances = self
            .op()
            .operations()
            .filter(|op| op.is("verif.formal"))
            .flat_map(Op::operations)
            .filter(|op| op.is("hw.instance"));
        for op in instances.into_iter().chain(formal_instances) {
            if let Some(&values) = parameters.get(&op.name("moduleName")?) {
                op.set_attr("parameters", values);
            }
        }
        for (wire, name) in roms {
            replace_rom(wire, &name)?;
        }
        Ok(self)
    }
}

fn preset(op: Op<'_>, data: &str) -> Result<()> {
    let rw = Rewriter::new(op, "FIRRTL preset");
    if !op.is("seq.firreg") || op.attr("preset").is_some() {
        return Err(rw.error("expected one power-on value on a register"));
    }
    let width = unsafe { hwGetBitWidth(op.result().ty()) };
    if width <= 0 {
        return Err(rw.error("expected a fixed-width register"));
    }
    op.set_attr("preset", integer(rw, data, Some(width), false)?);
    Ok(())
}

fn parameter(op: Op<'_>, data: &str) -> Result<MlirAttribute> {
    let rw = Rewriter::new(op, "FIRRTL parameter");
    // Distinguish negative bindings from unsigned masks with the same bits.
    let signed = data.starts_with('s');
    let data = data.strip_prefix('s').unwrap_or(data);
    let (value, name) = data
        .match_indices('_')
        .nth(1)
        .filter(|(index, _)| op.is("hw.module") && index + 1 < data.len())
        .map(|(index, _)| (&data[..index], &data[index + 1..]))
        .ok_or_else(|| rw.error("expected a named module parameter"))?;
    let value = integer(rw, value, None, signed)?;
    Ok(unsafe { hwParamDeclAttrGet(string(name), mlirAttributeGetType(value), value) })
}

/// Parse <decimal width>_<hex bits> directly into little-endian 64-bit limbs.
/// Both long RAM images and non-word-aligned integer values stay exact.
fn integer(
    rw: Rewriter<'_>,
    data: &str,
    expected: Option<i64>,
    signed: bool,
) -> Result<MlirAttribute> {
    let (size, hex) = data
        .split_once('_')
        .ok_or_else(|| rw.error("missing bit width"))?;
    let bits = size
        .parse::<u32>()
        .ok()
        .filter(|&n| {
            n > 0
                && n < WIDTH_LIMIT
                && !size.starts_with('+')
                && expected.is_none_or(|w| w == i64::from(n))
        })
        .ok_or_else(|| rw.error("invalid bit width"))?;
    if hex.is_empty() || hex.len() > bits.div_ceil(4) as usize {
        return Err(rw.error("invalid value length"));
    }
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(rw.error("invalid hexadecimal value"));
    }
    let mut words = vec![0; bits.div_ceil(64) as usize];
    for (out, digits) in words.iter_mut().zip(hex.as_bytes().rchunks(16)) {
        let digits = std::str::from_utf8(digits).expect("hexadecimal digits");
        *out = u64::from_str_radix(digits, 16).expect("at most 16 hexadecimal digits");
    }
    if bits % 64 != 0 && words[words.len() - 1] >> (bits % 64) != 0 {
        return Err(rw.error("value exceeds bit width"));
    }
    let ty = if signed {
        unsafe { mlirIntegerTypeSignedGet(rw.ctx, bits) }
    } else {
        rw.integer(bits)
    };
    Ok(unsafe { mlirIntegerAttrGetFromWords(ty, words.len() as u32, words.as_ptr()) })
}

// firtool folds a constant vector into hw.aggregate_constant. Keep a named
// array in the IR while avoiding packed assignment patterns in Icarus.
fn replace_rom(wire: Op<'_>, name: &str) -> Result<()> {
    let rw = Rewriter::new(wire, "FIRRTL ROM");
    let array = wire.result().ty();
    let constant = wire
        .operand(0)
        .op("hw.aggregate_constant")
        .filter(|_| unsafe { hwTypeIsAArrayType(array) })
        .ok_or_else(|| rw.error("expected a named constant array"))?;
    let fields = constant.require("fields")?;
    let invalid = || rw.error("expected a one-dimensional vector of integer constants");
    let width =
        integer_width(unsafe { hwArrayTypeGetElementType(array) }).ok_or_else(invalid)? as usize;
    let depth = unsafe { hwArrayTypeGetSize(array) };
    let bits = unsafe { hwGetBitWidth(array) };
    if depth <= 0
        || bits <= 0
        || bits >= i64::from(WIDTH_LIMIT)
        || !unsafe { mlirAttributeIsAArray(fields) && mlirArrayAttrGetNumElements(fields) == depth }
        || bits as usize != width * depth as usize
    {
        return Err(invalid());
    }
    let mut packed = vec![0u64; (bits as usize).div_ceil(64)];
    // HW prints highest address first. The array and each element use little
    // endian limbs, even when an element straddles a limb boundary.
    for i in 0..depth {
        let field = unsafe { mlirArrayAttrGetElement(fields, depth - 1 - i) };
        if !unsafe {
            mlirAttributeIsAInteger(field)
                && mlirIntegerAttrGetValueBitWidth(field) as usize == width
        } {
            return Err(rw.error("inconsistent ROM element type"));
        }
        let offset = i as usize * width;
        let shift = offset % 64;
        for (j, limb) in words(field).into_iter().enumerate() {
            let index = offset / 64 + j;
            packed[index] |= limb << shift;
            if shift != 0 && index + 1 < packed.len() {
                packed[index + 1] |= limb >> (64 - shift);
            }
        }
    }
    let ty = rw.integer(bits as u32);
    let value = unsafe { mlirIntegerAttrGetFromWords(ty, packed.len() as u32, packed.as_ptr()) };
    let data = rw.value("hw.constant", ty, &[], &[("value", value)])?;
    let rom = rw.value(
        "hw.bitcast",
        array,
        &[data],
        &[("rhdl.memory", rw.string(name))],
    )?;
    // Non-SDK attributes like "keep" must remain on the named wire.
    if wire.attr(ANNOTATIONS).is_some() {
        wire.set_operand(0, rom);
    } else {
        wire.result().replace(rom);
        wire.erase()?;
    }
    if !constant.result().has_users() {
        constant.erase()?;
    }
    Ok(())
}
