//! FIRRTL lowering can fold away a connect even for scalar outputs.
//! Keep the assignment site alongside the declaration on each HW port.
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
        let dirs = module.require("portDirections")?;
        // SAFETY: Check the attribute kind and length before accessing it
        // by port index. All the attributes share the module's context.
        if !unsafe {
            mlirAttributeIsADenseBoolArray(dirs)
                && mlirDenseArrayGetNumElements(dirs) == names.len() as isize
        } {
            return Err("Inconsistent FIRRTL port directions".into());
        }
        for (i, (value, name)) in body.args().zip(names).enumerate() {
            let ty = value.ty();
            // Skip high fan-out inputs such as clocks. Input aggregates
            // can still contain flipped, driven leaves.
            if !unsafe {
                mlirDenseBoolArrayGetElement(dirs, i as isize)
                    || firrtlTypeIsABundle(ty)
                    || firrtlTypeIsAVector(ty)
            } {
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

#[test]
fn scalar_outputs_keep_their_own_assignments_when_a_value_is_shared() {
    let context = crate::Context::new().unwrap();
    let source = br#"firrtl.circuit "Assignments" {
      firrtl.module @Assignments(in %a: !firrtl.uint<1> loc("pins.rb":1:1),
                                 out %p: !firrtl.uint<1> loc("pins.rb":2:1),
                                 out %q: !firrtl.uint<1> loc("pins.rb":3:1)) {
        %v = firrtl.not %a : (!firrtl.uint<1>) -> !firrtl.uint<1> loc("logic.rb":8:1)
        firrtl.matchingconnect %p, %v : !firrtl.uint<1> loc("logic.rb":9:1)
        firrtl.matchingconnect %q, %v : !firrtl.uint<1> loc("logic.rb":11:1)
      }
    }"#;
    let bytes = context
        .parse(source.to_vec())
        .unwrap()
        .lower_firrtl_with_ports(true)
        .unwrap();
    let lowered = context.parse(bytes).unwrap();
    let module = definitions(lowered.op()).next().unwrap();
    let locs = elements(module.require("result_locs").unwrap()).unwrap();
    assert_eq!(locs.len(), 2);
    for (loc, (declaration, assignment)) in locs.zip([(2, 9), (3, 11)]) {
        // SAFETY: the verified result location belongs to the live module.
        let text = unsafe {
            assert!(mlirAttributeIsALocation(loc));
            String::from_utf8(loc_text(mlirLocationFromAttribute(loc))).unwrap()
        };
        assert!(
            text.contains(&format!(r#""pins.rb":{declaration}:1"#)),
            "{text}"
        );
        assert!(
            text.contains(&format!(r#""logic.rb":{assignment}:1"#)),
            "{text}"
        );
    }
}
