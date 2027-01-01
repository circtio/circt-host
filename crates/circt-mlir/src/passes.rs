use super::{bytes, ir::Op, string, sys, Context, Module, Result};

mod ports;

/// Managers own their attached C passes. Options are scoped to one invocation.
struct Manager(sys::MlirPassManager);
struct Options(sys::CirctFirtoolFirtoolOptions);

impl Drop for Manager {
    fn drop(&mut self) {
        unsafe { sys::mlirPassManagerDestroy(self.0) }
    }
}
impl Drop for Options {
    fn drop(&mut self) {
        unsafe { sys::circtFirtoolOptionsDestroy(self.0) }
    }
}

impl Manager {
    fn new(ctx: &Context) -> Self {
        Self(unsafe { sys::mlirPassManagerCreate(ctx.0) })
    }

    fn run(&self, module: &mut Module<'_>, label: &str) -> Result<()> {
        // SAFETY: The manager and module were created in the same context.
        // The exclusive borrow keeps transient IR handles out of pass code.
        if unsafe { sys::mlirPassManagerRunOnOp(self.0, module.root()) }.value == 0 {
            return Err(label.into());
        }
        module.verify(label)
    }
}

impl Module<'_> {
    /// The input is the pinned parser's FIRRTL dialect module. Return the HW
    /// module before projection and before restoration of SDK metadata.
    pub fn lower_firrtl(self) -> Result<Vec<u8>> {
        self.lower_firrtl_with_ports(false)
    }

    /// Project aggregate ports through the whole instance tree when a
    /// frontend addresses leaf signals, including on private modules.
    pub fn lower_firrtl_with_ports(mut self, scalar: bool) -> Result<Vec<u8>> {
        // SAFETY: Both handles stay in this scope and only attached operations
        // of the verified input are accessed before running the passes.
        unsafe {
            let first = sys::mlirBlockGetFirstOperation(sys::mlirModuleGetBody(self.raw));
            if first.ptr.is_null()
                || bytes(sys::mlirIdentifierStr(sys::mlirOperationGetName(first)))
                    != b"firrtl.circuit"
                || !sys::mlirOperationGetNextInBlock(first).ptr.is_null()
            {
                return Err("Expected a single FIRRTL circuit".into());
            }
            let options = Options(sys::circtFirtoolOptionsCreateDefault());
            let pm = Manager::new(self.context);
            // The API starts in Release mode, which overrides preserve-values.
            // Request the CLI default explicitly or named wires are lost.
            sys::circtFirtoolOptionsSetBuildMode(options.0, sys::CIRCT_FIRTOOL_BUILD_MODE_DEFAULT);
            sys::circtFirtoolOptionsSetPreserveAggregate(
                options.0,
                sys::CIRCT_FIRTOOL_PRESERVE_AGGREGATE_MODE_ONE_DIM_VEC,
            );
            sys::circtFirtoolOptionsSetPreserveValues(
                options.0,
                sys::CIRCT_FIRTOOL_PRESERVE_VALUES_MODE_NAMED,
            );
            let mut sites = ports::PortSites::default();
            if scalar {
                // Scalarize module boundaries, not internal storage. Splitting
                // a ROM or a preset register duplicates the whole image on
                // each word and loses its width and indexing semantics.
                let convention =
                    sys::firrtlAttrGetConvention(self.context.0, sys::FIRRTL_CONVENTION_SCALARIZED);
                for op in Op::wrap(first).operations() {
                    if matches!(
                        op.kind(),
                        "firrtl.module" | "firrtl.extmodule" | "firrtl.intmodule"
                    ) {
                        op.set_attr("convention", convention);
                        if op.is("firrtl.module") {
                            sites.collect(op)?;
                        }
                    }
                }
                // FIRRTL 7 permits partial domain associations. Never erase
                // them before checking the circuit, including public ports.
                sys::circtFirtoolOptionsSetDomainMode(
                    options.0,
                    sys::CIRCT_FIRTOOL_DOMAIN_MODE_INFER_ALL,
                );
            }
            sys::circtFirtoolOptionsSetNoDedup(options.0, true);
            if sys::circtFirtoolPopulatePreprocessTransforms(pm.0, options.0).value == 0
                || sys::circtFirtoolPopulateCHIRRTLToLowFIRRTL(pm.0, options.0).value == 0
                || sys::circtFirtoolPopulateLowFIRRTLToHW(pm.0, options.0, string("-")).value == 0
            {
                return Err("Cannot populate FIRRTL lowering passes".into());
            }
            pm.run(&mut self, "FIRRTL lowering failed")?;
            sites.restore(self.op())?;
        }
        Ok(self.bytecode())
    }

    pub fn lower_scf(mut self) -> Result<Vec<u8>> {
        let pm = Manager::new(self.context);
        // Only call on the LLHD-wrapped design. Running this while procedural
        // operations remain in the HW module creates invalid branch blocks.
        unsafe {
            sys::mlirPassManagerAddOwnedPass(pm.0, sys::mlirCreateConversionSCFToControlFlowPass());
        }
        pm.run(&mut self, "SCF to CF conversion failed")?;
        Ok(self.bytecode())
    }

    pub(crate) fn moore_to_core(&mut self) -> Result<()> {
        let pm = Manager::new(self.context);
        unsafe {
            for pass in [
                sys::mlirCreateCIRCTConversionConvertMooreToCore(),
                sys::mlirCreateTransformsCSEPass(),
                sys::mlirCreateTransformsCanonicalizerPass(),
            ] {
                sys::mlirPassManagerAddOwnedPass(pm.0, pass);
            }
        }
        pm.run(self, "Moore to LLHD conversion failed")
    }
}
