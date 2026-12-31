//! Replace selected HW module bodies without round-tripping unrelated
//! definitions, parameters or source locations through frontend objects.
use crate::{bytes, ir::*, rewrite::Rewriter, string, sys::*, Module, Result};
use std::collections::BTreeMap;

type Outputs<'a> = BTreeMap<&'a str, (&'a str, &'a str)>;

// Arguments are groups of module, output count, then (port, kind, value)
// triples. No field is shell-split, and no caller-provided MLIR is spliced.
fn parse(args: &[String]) -> Result<BTreeMap<&str, Outputs<'_>>> {
    let mut modules = BTreeMap::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(name) = args.next() {
        let length = args
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or("Invalid stub output count")?;
        let mut outputs = Outputs::new();
        for _ in 0..length {
            let (Some(port), Some(kind), Some(data)) = (args.next(), args.next(), args.next())
            else {
                return Err("Incomplete stub output".into());
            };
            if !matches!(kind, "signal" | "value") || outputs.insert(port, (kind, data)).is_some() {
                return Err(format!("Invalid stub output @{name}.{port}"));
            }
        }
        if modules.insert(name, outputs).is_some() {
            return Err(format!("Duplicate stub module @{name}"));
        }
    }
    Ok(modules)
}

fn literal<'a>(rw: Rewriter<'a>, ty: MlirType, text: &str) -> Result<Value<'a>> {
    let width = integer_width(ty).ok_or("Stub constant requires an integer output")?;
    let digits = text.strip_prefix('-').unwrap_or(text);
    let invalid = || format!("Invalid stub literal {text:?} for i{width}");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    // Use the same APInt parser as HW assembly, including its range checks.
    // The upstream lexer requires a sentinel after the last byte.
    let attr_text = format!("{text} : i{width}\0");
    let attr = unsafe { mlirAttributeParseGet(rw.ctx, string(&attr_text[..attr_text.len() - 1])) };
    if attr.ptr.is_null() || unsafe { mlirAttributeGetType(attr) } != ty {
        return Err(invalid());
    }
    rw.value("hw.constant", ty, &[], &[("value", attr)])
}

fn replace(module: Op<'_>, mut outputs: Outputs<'_>) -> Result<()> {
    let module_ty = module.module_type()?;
    let region = module.regions().next().ok_or("Missing HW module region")?;
    let body = module.body().ok_or("Missing HW module body")?;
    let loc = body.terminator()?.loc();
    let types: Vec<_> = body.args().map(|arg| arg.ty()).collect();
    let locations: Vec<_> = body
        .args()
        .map(|arg| unsafe { mlirValueGetLocation(arg.0) })
        .collect();
    // SAFETY: Only the module handle, interned types and locations are used
    // after moving the entire old region into a temporary owner. MLIR drops
    // all cross-operation uses in that region before deleting the blocks.
    // The new block and terminator transfer to the existing module region.
    let (block, terminator) = unsafe {
        let old = mlirRegionCreate();
        mlirRegionTakeBody(old, region);
        mlirRegionDestroy(old);
        let block = mlirBlockCreate(types.len() as isize, types.as_ptr(), locations.as_ptr());
        mlirRegionAppendOwnedBlock(region, block);
        let mut state = mlirOperationStateGet(string("hw.output"), loc);
        let output = mlirOperationCreate(&mut state);
        if output.ptr.is_null() {
            return Err("Unable to create stub output".into());
        }
        mlirBlockAppendOwnedOperation(block, output);
        (Block::wrap(block), Op::wrap(output))
    };
    let rw = Rewriter::new(terminator, "HW stub");
    let mut inputs = BTreeMap::new();
    for (i, arg) in block.args().enumerate() {
        let name = unsafe { bytes(hwModuleTypeGetInputName(module_ty, i as isize)) };
        inputs.insert(name, arg);
    }
    let mut values = Vec::new();
    for i in 0..unsafe { hwModuleTypeGetNumOutputs(module_ty) } {
        let name = std::str::from_utf8(unsafe { bytes(hwModuleTypeGetOutputName(module_ty, i)) })
            .map_err(|_| "Invalid stub output name")?;
        let ty = unsafe { hwModuleTypeGetOutputType(module_ty, i) };
        let value = match outputs.remove(name) {
            Some(("signal", source)) => {
                let input = *inputs
                    .get(source.as_bytes())
                    .ok_or_else(|| format!("Unknown stub input {source}"))?;
                if input.ty() != ty {
                    return Err(format!("Stub type mismatch between {source} and {name}"));
                }
                input
            }
            Some((_, constant)) => literal(rw, ty, constant)?,
            None => literal(rw, ty, "0")?,
        };
        values.push(value);
    }
    if let Some(port) = outputs.keys().next() {
        return Err(format!("Unknown stub output {port}"));
    }
    terminator.set_operands(&values);
    Ok(())
}

impl Module<'_> {
    pub fn stub_modules(self, args: &[String]) -> Result<Vec<u8>> {
        let mut requests = parse(args)?;
        for module in definitions(self.op()) {
            let name = module.name("sym_name")?;
            if let Some(outputs) = requests.remove(name.as_str()) {
                replace(module, outputs)?;
            }
        }
        if let Some(name) = requests.keys().next() {
            return Err(format!("Unknown stub module @{name}"));
        }
        self.verify("Failed to verify HW stubs")?;
        Ok(self.assembly())
    }
}
