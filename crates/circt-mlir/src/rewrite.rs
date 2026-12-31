//! Build typed operations before an existing, live operation. All IR in one
//! rewrite belongs to a single context. MLIR takes ownership on insertion.
use crate::{ir::*, string, sys::*, Result};
use std::fmt::Display;

#[derive(Clone, Copy)]
pub(crate) struct Rewriter<'a> {
    pub anchor: Op<'a>,
    pub ctx: MlirContext,
    pub loc: MlirLocation,
    pub label: &'a str,
}

impl<'a> Rewriter<'a> {
    pub fn new(anchor: Op<'a>, label: &'a str) -> Self {
        Self {
            anchor,
            ctx: anchor.context(),
            loc: anchor.loc(),
            label,
        }
    }

    pub fn error(self, message: impl Display) -> String {
        format!("{} at {}: {message}", self.label, self.anchor.location())
    }

    pub fn create(
        self,
        kind: &str,
        ty: Option<MlirType>,
        operands: &[Value<'a>],
        attrs: &[(&str, MlirAttribute)],
    ) -> Result<Op<'a>> {
        // SAFETY: All views refer to a live module and share a context. The
        // state copies each array. Value has the same representation as
        // MlirValue. Constructing the operation frees the temporary state.
        unsafe {
            let mut state = mlirOperationStateGet(string(kind), self.loc);
            if let Some(t) = ty {
                mlirOperationStateAddResults(&mut state, 1, &t);
            }
            if !operands.is_empty() {
                mlirOperationStateAddOperands(
                    &mut state,
                    operands.len() as isize,
                    operands.as_ptr().cast(),
                );
            }
            for &(key, value) in attrs {
                let attr = mlirNamedAttributeGet(mlirIdentifierGet(self.ctx, string(key)), value);
                mlirOperationStateAddAttributes(&mut state, 1, &attr);
            }
            let op = mlirOperationCreate(&mut state);
            if op.ptr.is_null() {
                return Err(self.error(format!("failed to construct {kind}")));
            }
            mlirBlockInsertOwnedOperationBefore(self.anchor.block().0, self.anchor.0, op);
            Ok(Op::wrap(op))
        }
    }

    pub fn value(
        self,
        kind: &str,
        ty: MlirType,
        args: &[Value<'a>],
        attrs: &[(&str, MlirAttribute)],
    ) -> Result<Value<'a>> {
        Ok(self.create(kind, Some(ty), args, attrs)?.result())
    }

    pub fn integer(self, bits: u32) -> MlirType {
        unsafe { mlirIntegerTypeGet(self.ctx, bits) }
    }

    pub fn i32(self, n: u32) -> MlirAttribute {
        unsafe { mlirIntegerAttrGet(self.integer(32), i64::from(n)) }
    }

    pub fn string(self, text: &str) -> MlirAttribute {
        unsafe { mlirStringAttrGet(self.ctx, string(text)) }
    }

    pub fn array(self, values: &[MlirAttribute]) -> MlirAttribute {
        unsafe { mlirArrayAttrGet(self.ctx, values.len() as isize, values.as_ptr()) }
    }

    pub fn constant(self, bits: u32, n: i64) -> Result<Value<'a>> {
        let ty = self.integer(bits);
        let attr = unsafe { mlirIntegerAttrGet(ty, n) };
        self.value("hw.constant", ty, &[], &[("value", attr)])
    }

    pub fn extract(self, v: Value<'a>, low: u32, bits: u32) -> Result<Value<'a>> {
        self.value(
            "comb.extract",
            self.integer(bits),
            &[v],
            &[("lowBit", self.i32(low))],
        )
    }
}
