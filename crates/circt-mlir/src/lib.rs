//! Ownership boundary for a single compiler worker. Only owned bytes and
//! diagnostics leave the process. Contexts, modules and all operation handles
//! remain local. A transformation consumes its input so failed rewrites can
//! never be observed by callers or run through a second pipeline.
use circt_sys as sys;
use std::ffi::c_void;

mod arc;
mod initializers;
mod inspect;
mod ir;
mod metadata;
mod passes;
mod process;
mod project;
mod rewrite;
mod signals;
mod stubs;

pub type Result<T> = std::result::Result<T, String>;

pub struct Context(sys::MlirContext);
pub struct Module<'c> {
    raw: sys::MlirModule,
    context: &'c Context,
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: Module borrows Context. The final borrow has ended.
        unsafe { sys::mlirContextDestroy(self.0) }
    }
}

impl Drop for Module<'_> {
    fn drop(&mut self) {
        // SAFETY: The parser transferred ownership, and no other owner exists.
        unsafe { sys::mlirModuleDestroy(self.raw) }
    }
}

impl Context {
    pub fn new() -> Result<Self> {
        // SAFETY: The dialect handles have static storage in the pinned shared
        // libraries. We keep those libraries loaded until the worker exits.
        unsafe {
            let ctx = Self(sys::mlirContextCreateWithThreading(false));
            for handle in [
                sys::mlirGetDialectHandle__hw__(),
                sys::mlirGetDialectHandle__comb__(),
                sys::mlirGetDialectHandle__arc__(),
                sys::mlirGetDialectHandle__seq__(),
                sys::mlirGetDialectHandle__sv__(),
                sys::mlirGetDialectHandle__llhd__(),
                sys::mlirGetDialectHandle__synth__(),
                sys::mlirGetDialectHandle__debug__(),
                sys::mlirGetDialectHandle__verif__(),
                sys::mlirGetDialectHandle__sim__(),
                sys::mlirGetDialectHandle__ltl__(),
                sys::mlirGetDialectHandle__om__(),
                sys::mlirGetDialectHandle__emit__(),
                sys::mlirGetDialectHandle__cf__(),
                sys::mlirGetDialectHandle__moore__(),
                sys::mlirGetDialectHandle__firrtl__(),
                sys::mlirGetDialectHandle__chirrtl__(),
                sys::mlirGetDialectHandle__arith__(),
                sys::mlirGetDialectHandle__func__(),
                sys::mlirGetDialectHandle__scf__(),
            ] {
                if sys::mlirDialectHandleLoadDialect(handle, ctx.0)
                    .ptr
                    .is_null()
                {
                    return Err("Cannot load a required MLIR dialect".into());
                }
            }
            Ok(ctx)
        }
    }

    pub fn parse(&self, mut bytes: Vec<u8>) -> Result<Module<'_>> {
        const INVALID: &str = "Unable to read verified CIRCT module";
        // MLIR's text lexer may peek at the byte immediately after the input.
        // Preserve interior NULs because bytecode is also valid here.
        let length = bytes.len();
        bytes.push(0);
        // SAFETY: The parser owns its result and consumes the input synchronously.
        let raw = unsafe { sys::mlirModuleCreateParse(self.0, string(&bytes[..length])) };
        if raw.ptr.is_null() {
            return Err(INVALID.into());
        }
        let module = Module { raw, context: self };
        module.verify(INVALID)?;
        Ok(module)
    }
}

impl Module<'_> {
    fn root(&self) -> sys::MlirOperation {
        // SAFETY: The returned view is only used within this module's lifetime.
        unsafe { sys::mlirModuleGetOperation(self.raw) }
    }

    fn verify(&self, why: &str) -> Result<()> {
        if unsafe { sys::mlirOperationVerify(self.root()) } {
            Ok(())
        } else {
            Err(why.to_owned())
        }
    }

    pub fn bytecode(&self) -> Vec<u8> {
        collect(|callback, data| unsafe {
            sys::mlirOperationWriteBytecode(self.root(), callback, data)
        })
    }

    pub fn assembly(&self) -> Vec<u8> {
        // SAFETY: Flags belong to this call. Both the module and flags remain
        // valid for the entire synchronous print.
        unsafe {
            let flags = sys::mlirOpPrintingFlagsCreate();
            sys::mlirOpPrintingFlagsEnableDebugInfo(flags, true, false);
            let out = collect(|callback, data| {
                sys::mlirOperationPrintWithFlags(self.root(), flags, callback, data)
            });
            sys::mlirOpPrintingFlagsDestroy(flags);
            out
        }
    }
}

fn string(bytes: &(impl AsRef<[u8]> + ?Sized)) -> sys::MlirStringRef {
    let s = bytes.as_ref();
    sys::MlirStringRef {
        data: s.as_ptr().cast(),
        length: s.len(),
    }
}

// SAFETY: The referenced storage must remain live for the returned slice.
unsafe fn bytes<'a>(s: sys::MlirStringRef) -> &'a [u8] {
    if s.length == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(s.data.cast(), s.length) }
    }
}

fn collect(f: impl FnOnce(sys::MlirStringCallback, *mut c_void)) -> Vec<u8> {
    unsafe extern "C" fn append(chunk: sys::MlirStringRef, data: *mut c_void) {
        // SAFETY: All callers use synchronous MLIR printing callbacks. The
        // vector below is live and exclusively accessible through data.
        unsafe {
            (&mut *data.cast::<Vec<u8>>()).extend_from_slice(bytes(chunk));
        }
    }
    let mut out = Vec::<u8>::new();
    f(Some(append), (&mut out as *mut Vec<u8>).cast());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn infer_widening_and_create_chirrtl_memory_without_cpp() {
        let context = Context::new().unwrap();
        // Exercise bindgen's by-value state layout and worker link set against
        // the pinned ABI. The temporary operation borrows the block arguments.
        unsafe {
            let ctx = context.0;
            let loc = sys::mlirLocationUnknownGet(ctx);
            let a = sys::firrtlTypeGetUInt(ctx, 8);
            let b = sys::firrtlTypeGetUInt(ctx, 1);
            assert!(!sys::chirrtlTypeGetCMemory(ctx, a, 4).ptr.is_null());
            let block = sys::mlirBlockCreate(2, [a, b].as_ptr(), [loc, loc].as_ptr());
            let values = [
                sys::mlirBlockGetArgument(block, 0),
                sys::mlirBlockGetArgument(block, 1),
            ];
            let mut state = sys::mlirOperationStateGet(string("firrtl.add"), loc);
            sys::mlirOperationStateAddOperands(&mut state, 2, values.as_ptr());
            sys::mlirOperationStateEnableResultTypeInference(&mut state);
            let op = sys::mlirOperationCreate(&mut state);
            assert!(!op.ptr.is_null());
            let result = sys::mlirValueGetType(sys::mlirOperationGetResult(op, 0));
            let width = sys::firrtlTypeGetBitWidth(result, true);
            sys::mlirOperationDestroy(op);
            sys::mlirBlockDestroy(block);
            assert_eq!(width, 9);
        }
    }

    #[test]
    fn text_bytecode_and_diagnostics() {
        let context = Context::new().unwrap();
        assert!(context.parse(b"not-an-operation".to_vec()).is_err());
        let source = b"hw.module @M(in %x: i3, out y: i3) { hw.output %x : i3 }";
        let module = context.parse(source.to_vec()).unwrap();
        let restored = context.parse(module.bytecode()).unwrap();
        assert_eq!(module.assembly(), restored.assembly());
    }
}
