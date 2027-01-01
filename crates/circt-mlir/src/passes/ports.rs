//! FIRRTL has a single location for a bundle or vector port. Lowering
//! copies that location onto every leaf and can fold away the connects.
//! Preserve each explicitly driven leaf on the resulting HW port.
use crate::{bytes, ir::*, rewrite::Rewriter, sys::*, Result};
use std::collections::HashMap;
use std::mem::MaybeUninit;

type Sites = Vec<(Vec<u8>, MlirType, MlirLocation)>;

/// Types and locations are immutable context-owned attributes. No operations or values
/// from the FIRRTL module can survive the pass manager.
#[derive(Default)]
pub(super) struct PortSites(HashMap<String, Sites>);

impl PortSites {
    pub fn collect(&mut self, module: Op<'_>) -> Result<()> {
        let Some(body) = module.body() else {
            return Ok(());
        };
        let mut sites = Sites::new();
        let names = elements(module.require("portNames")?)?;
        for (value, name) in body.args().zip(names) {
            // Only walk aggregate port use lists. Avoid scanning the body of
            // large modules with scalar interfaces or expanding unused lanes.
            let ty = value.ty();
            if !unsafe { firrtlTypeIsABundle(ty) || firrtlTypeIsAVector(ty) } {
                continue;
            }
            let mut stack = vec![(value, attribute(name))];
            while let Some((field, path)) = stack.pop() {
                for user in field.users() {
                    let suffix = match user.kind() {
                        "firrtl.subindex" => uint(user.require("index")?)?.to_string().into_bytes(),
                        "firrtl.subfield" => field_name(field, user)?,
                        "firrtl.matchingconnect" | "firrtl.connect" if user.operand(0) == field => {
                            sites.push((path.clone(), field.ty(), user.loc()));
                            continue;
                        }
                        _ => continue,
                    };
                    let mut next = path.clone();
                    next.push(b'_');
                    next.extend(suffix);
                    stack.push((user.result(), next));
                }
            }
        }
        if !sites.is_empty() {
            self.0.insert(module.name("sym_name")?, sites);
        }
        Ok(())
    }

    pub fn restore(self, root: Op<'_>) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        for module in definitions(root) {
            let Some(sites) = self.0.get(&module.name("sym_name")?) else {
                continue;
            };
            let Some(attr) = module.attr("result_locs") else {
                continue;
            };
            let ty = module.module_type()?;
            let rw = Rewriter::new(module, "FIRRTL output locations");
            let mut locations = elements(attr)?.collect::<Vec<_>>();
            let leaves = expand(sites, locations.len())?;
            // SAFETY: the verified HW module has an ordered result location
            // per output. The saved attributes belong to the same context.
            unsafe {
                if locations.len() != hwModuleTypeGetNumOutputs(ty) as usize {
                    return Err(rw.error("mismatched HW result locations"));
                }
                for (i, previous) in locations.iter_mut().enumerate() {
                    let name = bytes(hwModuleTypeGetOutputName(ty, i as isize));
                    let Some(sites) = leaves.get(name) else {
                        continue;
                    };
                    if !mlirAttributeIsALocation(*previous) {
                        return Err(rw.error("invalid HW result location"));
                    }
                    let mut combined = sites.clone();
                    combined.push(mlirLocationFromAttribute(*previous));
                    let loc = mlirLocationFusedGet(
                        rw.ctx,
                        combined.len() as isize,
                        combined.as_ptr(),
                        MlirAttribute {
                            ptr: std::ptr::null(),
                        },
                    );
                    *previous = mlirLocationGetAttribute(loc);
                }
            }
            module.set_attr("result_locs", rw.array(&locations));
        }
        Ok(())
    }
}

fn field_name(value: Value<'_>, field: Op<'_>) -> Result<Vec<u8>> {
    let i = uint(field.require("fieldIndex")?)? as usize;
    Ok(identifier(bundle_field(value.ty(), i)?.name))
}

/// Expand a whole-aggregate connection only after lowering has succeeded.
/// Use the FIRRTL type rather than matching a prefix of another port's name.
fn expand(sites: &Sites, count: usize) -> Result<HashMap<Vec<u8>, Vec<MlirLocation>>> {
    let mut leaves = HashMap::new();
    let mut stack = sites.clone();
    while let Some((mut path, ty, loc)) = stack.pop() {
        // SAFETY: FIRRTL types remain interned in the same live MLIR context.
        unsafe {
            if firrtlTypeIsAVector(ty) {
                let size = firrtlTypeGetVectorNumElements(ty);
                if size > count {
                    // A zero-width vector may have no physical outputs.
                    continue;
                }
                path.push(b'_');
                let element = firrtlTypeGetVectorElement(ty);
                for i in 0..size {
                    let mut next = path.clone();
                    next.extend(i.to_string().bytes());
                    stack.push((next, element, loc));
                }
            } else if firrtlTypeIsABundle(ty) {
                path.push(b'_');
                for i in 0..firrtlTypeGetBundleNumFields(ty) {
                    let field = bundle_field(ty, i)?;
                    let mut next = path.clone();
                    next.extend(identifier(field.name));
                    stack.push((next, field.type_, loc));
                }
            } else {
                leaves.entry(path).or_insert_with(Vec::new).push(loc);
            }
        }
    }
    Ok(leaves)
}

fn bundle_field(ty: MlirType, i: usize) -> Result<FIRRTLBundleField> {
    let mut item = MaybeUninit::uninit();
    // SAFETY: Check the type and index before accessing the field descriptor.
    unsafe {
        if !firrtlTypeIsABundle(ty)
            || i >= firrtlTypeGetBundleNumFields(ty)
            || !firrtlTypeGetBundleFieldByIndex(ty, i, item.as_mut_ptr())
        {
            return Err("Invalid FIRRTL bundle field".into());
        }
        Ok(item.assume_init())
    }
}
