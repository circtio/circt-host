//! The inspection protocols use little-endian u32 lengths and stable IDs
//! scoped to one module. Interning values on first use handles back edges.
use crate::{bytes, collect, ir::*, sys::*, Module, Result};
use std::collections::HashMap;
use std::mem::MaybeUninit;

#[derive(Default)]
struct Records {
    data: Vec<u8>,
    values: HashMap<MlirValue, usize>,
    blocks: HashMap<MlirBlock, usize>,
}

impl Records {
    fn num(&mut self, n: impl TryInto<u32>) -> Result<()> {
        let n = n
            .try_into()
            .map_err(|_| "CIRCT view exceeds 32-bit record size")?;
        self.data.extend(n.to_le_bytes());
        Ok(())
    }

    fn field(&mut self, s: impl AsRef<[u8]>) -> Result<()> {
        let s = s.as_ref();
        self.num(s.len())?;
        self.data.extend_from_slice(s);
        Ok(())
    }

    // Reserve the count first so a region need not be walked twice or copied.
    fn list<T>(
        &mut self,
        items: impl IntoIterator<Item = T>,
        mut item: impl FnMut(&mut Self, T) -> Result<()>,
    ) -> Result<()> {
        let start = self.data.len();
        self.num(0)?;
        let mut n = 0u32;
        for x in items {
            n = n
                .checked_add(1)
                .ok_or("CIRCT view exceeds 32-bit record size")?;
            item(self, x)?;
        }
        self.data[start..start + 4].copy_from_slice(&n.to_le_bytes());
        Ok(())
    }

    fn value_id(&mut self, v: Value<'_>) -> Result<()> {
        let id = self.values.len();
        let id = *self.values.entry(v.0).or_insert(id);
        self.num(id)
    }

    fn block_id(&mut self, b: Block<'_>) -> Result<()> {
        let id = self.blocks.len();
        let id = *self.blocks.entry(b.0).or_insert(id);
        self.num(id)
    }

    /// Preserve both sides of calls and the enclosing name, including
    /// locations fused by optimization. No parsing of assembly is needed.
    fn spans(&mut self, loc: MlirLocation) -> Result<()> {
        self.spans_with_outputs(loc, &[])
    }

    fn spans_with_outputs(&mut self, loc: MlirLocation, outputs: &[MlirLocation]) -> Result<()> {
        let mut spans = Vec::new();
        let mut stack = Vec::with_capacity(outputs.len() + 1);
        stack.extend(outputs.iter().rev().map(|&loc| (loc, None)));
        stack.push((loc, None));
        // SAFETY: Location storage is immutable and owned by the live context.
        unsafe {
            while let Some((loc, name)) = stack.pop() {
                if mlirLocationIsAFileLineColRange(loc) {
                    spans.push((loc, name));
                } else if mlirLocationIsAName(loc) {
                    stack.push((
                        mlirLocationNameGetChildLoc(loc),
                        Some(mlirLocationNameGetName(loc)),
                    ));
                } else if mlirLocationIsACallSite(loc) {
                    stack.push((mlirLocationCallSiteGetCaller(loc), name));
                    stack.push((mlirLocationCallSiteGetCallee(loc), name));
                } else if mlirLocationIsAFused(loc) {
                    let n = mlirLocationFusedGetNumLocations(loc) as usize;
                    let mut nested = vec![loc; n];
                    mlirLocationFusedGetLocations(loc, nested.as_mut_ptr());
                    stack.extend(nested.into_iter().rev().map(|x| (x, name)));
                }
            }
            self.list(spans, |out, (loc, name)| {
                out.field(identifier(mlirLocationFileLineColRangeGetFilename(loc)))?;
                out.field(name.map(identifier).unwrap_or_default())?;
                out.num(mlirLocationFileLineColRangeGetStartLine(loc))?;
                out.num(mlirLocationFileLineColRangeGetStartColumn(loc))?;
                out.num(mlirLocationFileLineColRangeGetEndLine(loc))?;
                out.num(mlirLocationFileLineColRangeGetEndColumn(loc))
            })
        }
    }

    fn hw_type(&mut self, ty: MlirType) -> Result<()> {
        self.field(collect(|cb, p| unsafe { mlirTypePrint(ty, cb, p) }))?;
        if unsafe { seqTypeIsAClock(ty) } {
            self.num(1)
        } else if let Some(bits) = integer_width(ty) {
            self.num(bits)
        } else {
            self.num(unsafe { hwGetBitWidth(ty) }.max(0))
        }
    }

    /// A dense bool or i32 array has the same encoding in both protocols.
    fn dense(&mut self, a: MlirAttribute, tag: u32) -> Result<bool> {
        unsafe {
            let boolean = mlirAttributeIsADenseBoolArray(a);
            if !boolean && !mlirAttributeIsADenseI32Array(a) {
                return Ok(false);
            }
            self.num(tag)?;
            self.list(0..mlirDenseArrayGetNumElements(a), |out, i| {
                if boolean {
                    out.num(mlirDenseBoolArrayGetElement(a, i))
                } else {
                    out.num(mlirDenseI32ArrayGetElement(a, i) as u32)
                }
            })?;
            Ok(true)
        }
    }

    fn hw_attrs(&mut self, op: Op<'_>) -> Result<()> {
        self.list(op.attrs(), |out, pair| {
            let key = identifier(pair.name);
            out.field(&key)?;
            let a = pair.attribute;
            if unsafe { mlirAttributeIsAArray(a) } {
                if key == b"parameters" {
                    out.num(3)?;
                    out.list(elements(a)?, |out, param| unsafe {
                        if !hwAttrIsAParamDeclAttr(param) {
                            return Err("Invalid HW parameter declaration".into());
                        }
                        out.field(bytes(hwParamDeclAttrGetName(param)))?;
                        let ty = hwParamDeclAttrGetType(param);
                        let value = hwParamDeclAttrGetValue(param);
                        // The width lets a reader recover unsigned bit patterns
                        // from negative assembly spellings. Signed values keep their sign.
                        out.num(
                            integer_width(ty)
                                .filter(|_| !mlirIntegerTypeIsSigned(ty))
                                .unwrap_or(0),
                        )?;
                        out.field(if value.ptr.is_null() {
                            vec![]
                        } else {
                            attribute(value)
                        })
                    })
                } else {
                    out.num(1)?;
                    out.list(elements(a)?, |out, a| out.field(attribute(a)))
                }
            } else if out.dense(a, 2)? {
                Ok(())
            } else {
                out.num(0)?;
                out.field(attribute(a))
            }
        })
    }

    fn hw_operation(
        &mut self,
        op: Op<'_>,
        outputs: &HashMap<MlirValue, Vec<MlirLocation>>,
    ) -> Result<()> {
        self.field(op.kind())?;
        self.field(loc_text(op.loc()))?;
        // Only a single-result operation has an unambiguous set of
        // assignments. Instance results are resolved through child scopes.
        let sites = if op.results().len() == 1 {
            outputs.get(&op.result().0).map(Vec::as_slice)
        } else {
            None
        };
        self.spans_with_outputs(op.loc(), sites.unwrap_or_default())?;
        self.hw_attrs(op)?;
        self.list(op.operands(), Self::value_id)?;
        self.list(op.results(), |out, v| {
            out.value_id(v)?;
            let ty = v.ty();
            out.hw_type(ty)?;
            unsafe {
                if seqTypeIsAFirMem(ty) {
                    out.num(seqFirMemTypeGetDepth(ty))?;
                    out.num(seqFirMemTypeGetWidth(ty))?;
                    out.num(if seqFirMemTypeHasMask(ty) {
                        seqFirMemTypeGetMaskWidth(ty)
                    } else {
                        0
                    })
                } else if hwTypeIsAArrayType(ty) {
                    out.num(hwArrayTypeGetSize(ty))?;
                    out.num(integer_width(hwArrayTypeGetElementType(ty)).unwrap_or(0))?;
                    out.num(0)
                } else {
                    out.data.extend([0; 12]);
                    Ok(())
                }
            }
        })?;
        self.num(unsafe { mlirOperationGetNumRegions(op.0) })
    }

    fn hw_definition(&mut self, module: Op<'_>) -> Result<()> {
        self.values.clear();
        self.field(module.kind())?;
        self.field(loc_text(module.loc()))?;
        self.hw_attrs(module)?;
        let ty = module.module_type()?;
        let inputs = unsafe { hwModuleTypeGetNumInputs(ty) };
        unsafe {
            self.list(0..inputs, |out, i| {
                out.field(bytes(hwModuleTypeGetInputName(ty, i)))?;
                out.hw_type(hwModuleTypeGetInputType(ty, i))
            })?;
            self.list(0..hwModuleTypeGetNumOutputs(ty), |out, i| {
                out.field(bytes(hwModuleTypeGetOutputName(ty, i)))?;
                out.hw_type(hwModuleTypeGetOutputType(ty, i))
            })?;
        }
        if !module.is("hw.module") {
            return self.num(0);
        }
        let body = module
            .body()
            .filter(|body| body.args().len() == inputs as usize)
            .ok_or("Inconsistent hw.module block arguments")?;
        self.values
            .extend(body.args().enumerate().map(|(i, v)| (v.0, i)));
        // Keep the assignment sites of shared expressions. CSE preserves
        // the HW port locations but can discard all except the first
        // location on the operation feeding those ports.
        let mut outputs = HashMap::new();
        if let Some(locs) = module.attr("result_locs") {
            if let Some(terminator) = body.ops().find(|op| op.is("hw.output")) {
                for (value, attr) in terminator.operands().zip(elements(locs)?) {
                    // SAFETY: Both the location and its backing attribute
                    // belong to the live module. Check the kind before casting.
                    let loc = unsafe {
                        if !mlirAttributeIsALocation(attr) {
                            return Err("Expected HW result location".into());
                        }
                        mlirLocationFromAttribute(attr)
                    };
                    outputs.entry(value.0).or_insert_with(Vec::new).push(loc);
                }
            }
        }
        self.list(body.ops(), |out, op| out.hw_operation(op, &outputs))
    }

    fn source_type(&mut self, ty: MlirType) -> Result<()> {
        self.field(collect(|cb, p| unsafe { mlirTypePrint(ty, cb, p) }))?;
        // SAFETY: The dialect-specific queries are guarded by the matching
        // predicates. Out-parameters are read only after the getter succeeds.
        unsafe {
            if let Some(n) = integer_width(ty) {
                self.field(if mlirIntegerTypeIsSigned(ty) {
                    "sint"
                } else if mlirIntegerTypeIsUnsigned(ty) {
                    "uint"
                } else {
                    "integer"
                })?;
                return self.num(n + 1);
            }
            let tag = if firrtlTypeIsAUInt(ty) {
                "uint"
            } else if firrtlTypeIsASInt(ty) {
                "sint"
            } else if firrtlTypeIsAClock(ty) {
                "clock"
            } else if firrtlTypeIsAAsyncReset(ty) {
                "async_reset"
            } else if firrtlTypeIsAReset(ty) {
                "reset"
            } else if firrtlTypeIsAAnalog(ty) {
                "analog"
            } else if firrtlTypeIsAVector(ty) {
                "vector"
            } else if firrtlTypeIsABundle(ty) {
                "bundle"
            } else {
                self.field(
                    if bytes(mlirDialectGetNamespace(mlirTypeGetDialect(ty))) == b"moore" {
                        "moore"
                    } else {
                        "other"
                    },
                )?;
                return self.num(0);
            };
            self.field(tag)?;
            // An unknown width encodes as zero. FIRRTL also supports width 0.
            self.num(firrtlTypeGetBitWidth(ty, true) + 1)?;
            if tag == "vector" {
                self.num(firrtlTypeGetVectorNumElements(ty))?;
                self.source_type(firrtlTypeGetVectorElement(ty))?;
            } else if tag == "bundle" {
                self.list(0..firrtlTypeGetBundleNumFields(ty), |out, i| {
                    let mut item = MaybeUninit::uninit();
                    if !firrtlTypeGetBundleFieldByIndex(ty, i, item.as_mut_ptr()) {
                        return Err("Invalid FIRRTL bundle field".into());
                    }
                    let field = item.assume_init();
                    out.field(identifier(field.name))?;
                    out.num(field.isFlip)?;
                    out.source_type(field.type_)
                })?;
            }
        }
        Ok(())
    }

    fn source_attr(&mut self, a: MlirAttribute) -> Result<()> {
        unsafe {
            if mlirAttributeIsAArray(a) {
                self.num(1)?;
                self.list(elements(a)?, Self::source_attr)
            } else if mlirAttributeIsADictionary(a) {
                self.num(2)?;
                self.list(0..mlirDictionaryAttrGetNumElements(a), |out, i| {
                    let entry = mlirDictionaryAttrGetElement(a, i);
                    out.field(identifier(entry.name))?;
                    out.source_attr(entry.attribute)
                })
            } else if mlirAttributeIsAInteger(a) {
                self.num(3)?;
                let ty = mlirAttributeGetType(a);
                self.num(mlirTypeIsAInteger(ty) && mlirIntegerTypeIsSigned(ty))?;
                self.num(mlirIntegerAttrGetValueBitWidth(a))?;
                self.list(words(a), |out, value| {
                    out.data.extend(value.to_le_bytes());
                    Ok(())
                })
            } else if self.dense(a, 4)? {
                Ok(())
            } else {
                self.num(0)?;
                self.field(attribute(a))
            }
        }
    }

    fn source_header(&mut self, op: Op<'_>) -> Result<()> {
        self.spans(op.loc())?;
        self.list(op.attrs(), |out, pair| {
            out.field(identifier(pair.name))?;
            out.source_attr(pair.attribute)
        })?;
        unsafe {
            match op.kind() {
                "moore.module" => {
                    let ty = op.module_type()?;
                    self.list(
                        0..hwModuleTypeGetNumInputs(ty) + hwModuleTypeGetNumOutputs(ty),
                        |out, i| {
                            let mut port = MaybeUninit::uninit();
                            hwModuleTypeGetPort(ty, i, port.as_mut_ptr());
                            let port = port.assume_init();
                            out.field(attribute(port.name))?;
                            out.field(match port.dir {
                                d if d == Input => "in",
                                d if d == Output => "out",
                                _ => "inout",
                            })?;
                            out.source_type(port.type_)
                        },
                    )
                }
                "firrtl.module" | "firrtl.extmodule" => {
                    let names = op.require("portNames")?;
                    let dirs = op.require("portDirections")?;
                    let types = op.require("portTypes")?;
                    let n = mlirArrayAttrGetNumElements(names);
                    if mlirArrayAttrGetNumElements(types) != n
                        || mlirDenseArrayGetNumElements(dirs) != n
                    {
                        return Err("Inconsistent FIRRTL port attributes".into());
                    }
                    self.list(0..n, |out, i| {
                        out.field(attribute(mlirArrayAttrGetElement(names, i)))?;
                        out.field(if mlirDenseBoolArrayGetElement(dirs, i) {
                            "out"
                        } else {
                            "in"
                        })?;
                        out.source_type(as_type(mlirArrayAttrGetElement(types, i))?)
                    })
                }
                _ => self.num(0),
            }
        }
    }

    fn source_value(&mut self, v: Value<'_>) -> Result<()> {
        self.value_id(v)?;
        self.source_type(v.ty())
    }

    fn source_operation(&mut self, op: Op<'_>) -> Result<()> {
        self.field(op.kind())?;
        self.field(loc_text(op.loc()))?;
        self.source_header(op)?;
        self.list(op.operands(), Self::value_id)?;
        self.list(op.results(), Self::source_value)?;
        self.list(op.successors(), Self::block_id)?;
        self.list(op.regions(), |out, r| {
            out.list(Block::region(r), Self::source_block)
        })
    }

    fn source_block(&mut self, block: Block<'_>) -> Result<()> {
        self.block_id(block)?;
        self.list(block.args(), |out, arg| {
            out.source_value(arg)?;
            let loc = unsafe { mlirValueGetLocation(arg.0) };
            out.field(loc_text(loc))?;
            out.spans(loc)
        })?;
        self.list(block.ops(), Self::source_operation)
    }

    /// Compact source scans avoid constructing SSA maps or returning DAGs.
    fn landmarks(&mut self, op: Op<'_>, depth: usize) -> Result<()> {
        if matches!(
            op.kind(),
            "moore.module"
                | "moore.instance"
                | "moore.procedure"
                | "moore.detect_event"
                | "moore.assign"
                | "moore.blocking_assign"
                | "moore.nonblocking_assign"
                | "firrtl.module"
                | "firrtl.extmodule"
                | "firrtl.instance"
                | "firrtl.connect"
                | "firrtl.matchingconnect"
        ) {
            self.field(op.kind())?;
            self.num(depth)?;
            self.source_header(op)?;
        }
        for child in op.operations() {
            self.landmarks(child, depth + 1)?;
        }
        Ok(())
    }
}

impl Module<'_> {
    pub fn inspect(&self) -> Result<Vec<u8>> {
        let mut records = Records::default();
        records.field("RHDL-CAPI-4")?;
        records.list(module_ops(self.op()), Records::hw_definition)?;
        Ok(records.data)
    }

    pub fn inspect_source(&self, compact: bool) -> Result<Vec<u8>> {
        let mut records = Records::default();
        if compact {
            records.field("CIRCT-SOURCE-MODULES-1")?;
            records.landmarks(self.op(), 0)?;
            records.field("")?;
        } else {
            records.field("CIRCT-SOURCE-1")?;
            records.source_operation(self.op())?;
        }
        Ok(records.data)
    }
}
