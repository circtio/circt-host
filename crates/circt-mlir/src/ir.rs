//! Module-private IR views. Operations are borrowed from one live module.
//! Projections and transformations consume that module. Rewrites that erase
//! operations must finish all work with the erased value and its descendants
//! first. No construction or mutation method is part of the public interface.
use super::{bytes, collect, string, sys::*, Module, Result};
use std::marker::PhantomData;

macro_rules! handle {
    ($name:ident, $ty:ty) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(transparent)]
        pub(crate) struct $name<'a>(pub(crate) $ty, PhantomData<&'a Module<'a>>);
        impl $name<'_> {
            pub(crate) fn wrap(raw: $ty) -> Self {
                assert!(!raw.ptr.is_null(), concat!("null ", stringify!($ty)));
                Self(raw, PhantomData)
            }
        }
    };
}

handle!(Op, MlirOperation);
handle!(Block, MlirBlock);
handle!(Value, MlirValue);

/// MLIR identifiers are interned in their context. The only borrowed string
/// returned by Op::kind is the operation name, never an arbitrary attribute.
pub(crate) fn identifier(id: MlirIdentifier) -> Vec<u8> {
    unsafe { bytes(mlirIdentifierStr(id)).to_owned() }
}

/// Synthesizable LLHD can schedule an event in the current slot or one
/// zero-time scheduling step later. Never discard a physical delay.
pub(crate) fn immediate(time: MlirAttribute) -> bool {
    unsafe {
        llhdAttrIsATimeAttr(time)
            && llhdTimeAttrGetSeconds(time) == 0
            && llhdTimeAttrGetDelta(time).saturating_add(llhdTimeAttrGetEpsilon(time)) <= 1
    }
}

pub(crate) fn attribute(attr: MlirAttribute) -> Vec<u8> {
    unsafe {
        if mlirAttributeIsAString(attr) {
            bytes(mlirStringAttrGetValue(attr)).to_owned()
        } else if mlirAttributeIsAFlatSymbolRef(attr) {
            bytes(mlirFlatSymbolRefAttrGetValue(attr)).to_owned()
        } else {
            collect(|cb, data| mlirAttributePrint(attr, cb, data))
        }
    }
}

pub(crate) fn loc_text(loc: MlirLocation) -> Vec<u8> {
    collect(|cb, data| unsafe { mlirLocationPrint(loc, cb, data) })
}

pub(crate) fn as_type(attr: MlirAttribute) -> Result<MlirType> {
    if !unsafe { mlirAttributeIsAType(attr) } {
        return Err("Expected type attribute".into());
    }
    Ok(unsafe { mlirTypeAttrGetValue(attr) })
}

pub(crate) fn elements(
    attr: MlirAttribute,
) -> Result<impl ExactSizeIterator<Item = MlirAttribute>> {
    if !unsafe { mlirAttributeIsAArray(attr) } {
        return Err("Expected array attribute".into());
    }
    let n = unsafe { mlirArrayAttrGetNumElements(attr) };
    Ok((0..n).map(move |i| unsafe { mlirArrayAttrGetElement(attr, i) }))
}

pub(crate) fn integer_width(ty: MlirType) -> Option<u32> {
    unsafe { mlirTypeIsAInteger(ty).then(|| mlirIntegerTypeGetWidth(ty)) }
}

pub(crate) fn uint(attr: MlirAttribute) -> Result<u64> {
    if !unsafe { mlirAttributeIsAInteger(attr) && mlirIntegerAttrGetValueBitWidth(attr) <= 64 } {
        return Err("Expected integer up to 64 bits".into());
    }
    Ok(unsafe { mlirIntegerAttrGetValueUInt(attr) })
}

pub(crate) fn words(attr: MlirAttribute) -> Vec<u64> {
    // SAFETY: Called only on IntegerAttr, using the API's exact APInt word count.
    unsafe {
        let mut words = vec![0; mlirIntegerAttrGetValueNumWords(attr) as usize];
        mlirIntegerAttrGetValueWords(attr, words.as_mut_ptr());
        words
    }
}

pub(crate) fn module_ops(root: Op<'_>) -> impl Iterator<Item = Op<'_>> {
    root.body().into_iter().flat_map(Block::ops).filter(|op| {
        matches!(
            op.kind(),
            "hw.module" | "hw.module.extern" | "hw.module.generated"
        )
    })
}

pub(crate) fn definitions(root: Op<'_>) -> impl Iterator<Item = Op<'_>> {
    module_ops(root).filter(|op| op.is("hw.module"))
}

impl Module<'_> {
    pub(crate) fn op(&self) -> Op<'_> {
        Op::wrap(self.root())
    }

    pub fn link_wrapper(self, wrapper: Vec<u8>) -> Result<Vec<u8>> {
        self.append_wrapper(wrapper)?.project(&[], false)
    }

    pub fn link_wrapper_bytecode(self, wrapper: Vec<u8>) -> Result<Vec<u8>> {
        let linked = self.append_wrapper(wrapper)?;
        linked.verify("Invalid linked wrapper")?;
        Ok(linked.bytecode())
    }

    fn append_wrapper(self, wrapper: Vec<u8>) -> Result<Self> {
        let extra = self
            .context
            .parse(wrapper)
            .map_err(|_| "Unable to verify generated wrapper")?;
        let mut defs = definitions(extra.op());
        let found = defs.next().ok_or("Missing wrapper definition")?;
        if defs.next().is_some() {
            return Err("Multiple wrapper definitions".into());
        }
        // FIRRTL external stubs specify the concrete interface, not the
        // parameter types. Reuse the exact typed bindings of each verified
        // implementation instead of inferring their widths from the values.
        let mut defaults = std::collections::HashMap::new();
        for target in module_ops(self.op()) {
            if let Some(params) = target.attr("parameters") {
                if elements(params)?.len() != 0 {
                    defaults.insert(target.name("sym_name")?, params);
                }
            }
        }
        for inst in found.operations().filter(|op| op.is("hw.instance")) {
            if elements(inst.require("parameters")?)?.len() == 0 {
                if let Some(&params) = defaults.get(&inst.name("moduleName")?) {
                    inst.set_attr("parameters", params);
                }
            }
        }
        // SAFETY: Clone ownership passes to the target block. Neither the
        // wrapper's temporary table nor its declarations escape this method.
        unsafe {
            mlirBlockAppendOwnedOperation(mlirModuleGetBody(self.raw), mlirOperationClone(found.0))
        };
        Ok(self)
    }
}

impl<'a> Op<'a> {
    pub(crate) fn kind(self) -> &'a str {
        let spelling = unsafe { bytes(mlirIdentifierStr(mlirOperationGetName(self.0))) };
        std::str::from_utf8(spelling).expect("verified operation identifier")
    }

    pub(crate) fn is(self, kind: &str) -> bool {
        self.kind() == kind
    }

    pub(crate) fn loc(self) -> MlirLocation {
        unsafe { mlirOperationGetLocation(self.0) }
    }

    pub(crate) fn location(self) -> String {
        String::from_utf8_lossy(&loc_text(self.loc())).into_owned()
    }

    pub(crate) fn context(self) -> MlirContext {
        unsafe { mlirOperationGetContext(self.0) }
    }

    pub(crate) fn parent(self) -> Option<Self> {
        let op = unsafe { mlirOperationGetParentOperation(self.0) };
        (!op.ptr.is_null()).then(|| Self::wrap(op))
    }

    pub(crate) fn block(self) -> Block<'a> {
        Block::wrap(unsafe { mlirOperationGetBlock(self.0) })
    }

    pub(crate) fn regions(self) -> impl Iterator<Item = MlirRegion> + 'a {
        (0..unsafe { mlirOperationGetNumRegions(self.0) })
            .map(move |i| unsafe { mlirOperationGetRegion(self.0, i) })
    }

    pub(crate) fn blocks(self) -> impl Iterator<Item = Block<'a>> + 'a {
        self.regions().flat_map(Block::region)
    }

    pub(crate) fn body(self) -> Option<Block<'a>> {
        self.blocks().next()
    }

    pub(crate) fn operations(self) -> impl Iterator<Item = Op<'a>> + 'a {
        self.blocks().flat_map(Block::ops)
    }

    pub(crate) fn successors(self) -> impl Iterator<Item = Block<'a>> + 'a {
        (0..unsafe { mlirOperationGetNumSuccessors(self.0) })
            .map(move |i| Block::wrap(unsafe { mlirOperationGetSuccessor(self.0, i) }))
    }

    pub(crate) fn operand_count(self) -> usize {
        unsafe { mlirOperationGetNumOperands(self.0) as usize }
    }

    pub(crate) fn operand(self, i: usize) -> Value<'a> {
        assert!(
            i < self.operand_count(),
            "invalid {} operand {i}",
            self.kind()
        );
        Value::wrap(unsafe { mlirOperationGetOperand(self.0, i as isize) })
    }

    pub(crate) fn operands(self) -> impl ExactSizeIterator<Item = Value<'a>> + 'a {
        (0..self.operand_count()).map(move |i| self.operand(i))
    }

    pub(crate) fn results(self) -> impl ExactSizeIterator<Item = Value<'a>> + 'a {
        let count = unsafe { mlirOperationGetNumResults(self.0) as usize };
        (0..count).map(move |i| Value::wrap(unsafe { mlirOperationGetResult(self.0, i as isize) }))
    }

    pub(crate) fn result(self) -> Value<'a> {
        self.results().next().expect("operation with a result")
    }

    pub(crate) fn attrs(self) -> impl Iterator<Item = MlirNamedAttribute> + 'a {
        (0..unsafe { mlirOperationGetNumAttributes(self.0) })
            .map(move |i| unsafe { mlirOperationGetAttribute(self.0, i) })
    }

    pub(crate) fn attr(self, name: &str) -> Option<MlirAttribute> {
        let attr = unsafe { mlirOperationGetAttributeByName(self.0, string(name)) };
        (!attr.ptr.is_null()).then_some(attr)
    }

    pub(crate) fn require(self, name: &str) -> Result<MlirAttribute> {
        self.attr(name)
            .ok_or_else(|| format!("{} has no {name}", self.kind()))
    }

    pub(crate) fn name(self, name: &str) -> Result<String> {
        String::from_utf8(attribute(self.require(name)?))
            .map_err(|_| format!("Invalid UTF-8 in {name}"))
    }

    pub(crate) fn module_type(self) -> Result<MlirType> {
        let t = as_type(self.require("module_type")?)?;
        if !unsafe { hwTypeIsAModuleType(t) } {
            return Err("Expected HW module type".into());
        }
        Ok(t)
    }

    pub(crate) fn set_attr(self, name: &str, value: MlirAttribute) {
        unsafe { mlirOperationSetAttributeByName(self.0, string(name), value) }
    }

    pub(crate) fn remove_attr(self, name: &str) {
        unsafe {
            mlirOperationRemoveAttributeByName(self.0, string(name));
        }
    }

    pub(crate) fn set_operand(self, i: usize, value: Value<'a>) {
        assert!(
            i < self.operand_count(),
            "invalid {} operand {i}",
            self.kind()
        );
        unsafe { mlirOperationSetOperand(self.0, i as isize, value.0) }
    }

    pub(crate) fn set_operands(self, values: &[Value<'a>]) {
        // Value is repr(transparent) over MlirValue, the call copies the array.
        unsafe { mlirOperationSetOperands(self.0, values.len() as isize, values.as_ptr().cast()) }
    }

    pub(crate) fn set_loc(self, location: MlirLocation) {
        unsafe { mlirOperationSetLocation(self.0, location) }
    }

    /// Erase a leaf identified by a rewrite. Callers retain no handle to the
    /// operation, its results, or its nested operations beyond this call.
    pub(crate) fn erase(self) -> Result<()> {
        if self.results().any(|v| v.has_users()) {
            return Err(format!(
                "Cannot erase live {} at {}",
                self.kind(),
                self.location()
            ));
        }
        unsafe {
            mlirOperationRemoveFromParent(self.0);
            mlirOperationDestroy(self.0);
        }
        Ok(())
    }
}

impl<'a> Block<'a> {
    pub(crate) fn region(r: MlirRegion) -> impl Iterator<Item = Self> {
        let mut next = unsafe { mlirRegionGetFirstBlock(r) };
        std::iter::from_fn(move || {
            if next.ptr.is_null() {
                return None;
            }
            let block = Self::wrap(next);
            next = unsafe { mlirBlockGetNextInRegion(next) };
            Some(block)
        })
    }

    /// Snapshot the next pointer before yielding so replacing the current
    /// operation does not invalidate iteration.
    pub(crate) fn ops(self) -> impl Iterator<Item = Op<'a>> + 'a {
        let mut next = unsafe { mlirBlockGetFirstOperation(self.0) };
        std::iter::from_fn(move || {
            if next.ptr.is_null() {
                return None;
            }
            let op = Op::wrap(next);
            next = unsafe { mlirOperationGetNextInBlock(next) };
            Some(op)
        })
    }

    pub(crate) fn args(self) -> impl ExactSizeIterator<Item = Value<'a>> + 'a {
        let n = unsafe { mlirBlockGetNumArguments(self.0) as usize };
        (0..n).map(move |i| Value::wrap(unsafe { mlirBlockGetArgument(self.0, i as isize) }))
    }

    pub(crate) fn terminator(self) -> Result<Op<'a>> {
        let op = unsafe { mlirBlockGetTerminator(self.0) };
        if op.ptr.is_null() {
            return Err("Missing terminator".into());
        }
        Ok(Op::wrap(op))
    }

    pub(crate) fn parent(self) -> Op<'a> {
        Op::wrap(unsafe { mlirBlockGetParentOperation(self.0) })
    }
}

impl<'a> Value<'a> {
    pub(crate) fn ty(self) -> MlirType {
        unsafe { mlirValueGetType(self.0) }
    }

    pub(crate) fn producer(self) -> Option<Op<'a>> {
        unsafe { mlirValueIsAOpResult(self.0).then(|| Op::wrap(mlirOpResultGetOwner(self.0))) }
    }

    pub(crate) fn op(self, kind: &str) -> Option<Op<'a>> {
        self.producer().filter(|op| op.is(kind))
    }

    pub(crate) fn is(self, kind: &str) -> bool {
        self.op(kind).is_some()
    }

    pub(crate) fn result_number(self) -> usize {
        assert!(self.producer().is_some());
        unsafe { mlirOpResultGetResultNumber(self.0) as usize }
    }

    pub(crate) fn argument(self) -> Option<(Block<'a>, usize)> {
        unsafe {
            mlirValueIsABlockArgument(self.0).then(|| {
                (
                    Block::wrap(mlirBlockArgumentGetOwner(self.0)),
                    mlirBlockArgumentGetArgNumber(self.0) as usize,
                )
            })
        }
    }

    pub(crate) fn has_users(self) -> bool {
        unsafe { !mlirOpOperandIsNull(mlirValueGetFirstUse(self.0)) }
    }

    /// Snapshot the use-list. A rewrite may replace operand values.
    pub(crate) fn users(self) -> Vec<Op<'a>> {
        let mut users = vec![];
        unsafe {
            let mut current = mlirValueGetFirstUse(self.0);
            while !mlirOpOperandIsNull(current) {
                users.push(Op::wrap(mlirOpOperandGetOwner(current)));
                current = mlirOpOperandGetNextUse(current);
            }
        }
        users
    }

    pub(crate) fn replace(self, other: Self) {
        if self != other {
            unsafe { mlirValueReplaceAllUsesOfWith(self.0, other.0) }
        }
    }
}
