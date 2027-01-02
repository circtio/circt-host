//! FIRRTL object model properties are elaboration metadata, separate from hardware values.
use super::*;
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use std::fmt::Write;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    pub name: String,
    #[serde(rename = "class")]
    pub class_name: String,
    pub fields: IndexMap<String, Property>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Property {
    Integer {
        value: String,
    },
    Double {
        #[serde(deserialize_with = "extensions::real")]
        value: f64,
    },
    Bool {
        value: bool,
    },
    String {
        value: String,
    },
    Path {
        value: String,
    },
    LocalPath {
        signal: String,
    },
    List {
        items: Vec<Property>,
    },
    Expression {
        op: PropertyOp,
        args: Vec<Property>,
    },
    Reference {
        name: String,
        #[serde(rename = "class")]
        class_name: String,
    },
}

impl Property {
    pub(super) fn ty(&self) -> Result<String> {
        Ok(match self {
            Self::Expression { op, args } => op.check(args)?.1,
            Self::Integer { .. } => "Integer".into(),
            Self::Double { .. } => "Double".into(),
            Self::Bool { .. } => "Bool".into(),
            Self::String { .. } => "String".into(),
            Self::Path { .. } | Self::LocalPath { .. } => "Path".into(),
            Self::Reference { class_name, .. } => format!("Inst<{}>", ident(class_name)?),
            Self::List { items } => {
                let ty = items.first().ok_or("Empty untyped property list")?.ty()?;
                for item in items {
                    if item.ty()? != ty {
                        return Err("Inconsistent property list types".into());
                    }
                }
                format!("List<{ty}>")
            }
        })
    }
    pub(super) fn value(&self) -> Result<String> {
        Ok(match self {
            Self::Expression { op, args } => op.render(args)?,
            Self::Integer { value } => format!("Integer({})", crate::common::integer(value)?),
            Self::Double { value } if value.is_finite() => format!("Double({value:?})"),
            Self::Double { .. } => return Err("Non-finite object property".into()),
            Self::String { value } => format!("String({})", quoted(value)?),
            Self::LocalPath { .. } => return Err("Unresolved local property path".into()),
            Self::Path { value } => format!("path({})", quoted(value)?),
            Self::Bool { value } => format!("Bool({value})"),
            Self::List { items } => format!(
                "{}({})",
                self.ty()?,
                items
                    .iter()
                    .map(Self::value)
                    .collect::<Result<Vec<_>>>()?
                    .join(", ")
            ),
            Self::Reference { name, .. } => format!("_circt_object_{}", ident(name)?),
        })
    }
}

impl Metadata {
    pub(super) fn declaration(&self) -> Result<String> {
        let mut def = format!("  class {}:\n", ident(&self.class_name)?);
        let mut outputs = String::new();
        let mut body = String::new();
        if self.fields.is_empty() {
            return Err("A metadata class needs fields".into());
        }
        for (key, field) in &self.fields {
            ident(key)?;
            let ty = field.ty()?;
            writeln!(def, "    input _arg_{key}: {ty}").unwrap();
            writeln!(outputs, "    output {key}: {ty}").unwrap();
            writeln!(body, "    propassign {key}, _arg_{key}").unwrap();
        }
        Ok(def + &outputs + &body)
    }
    pub(super) fn emit(&self, ports: &mut String, body: &mut String) -> Result<()> {
        let name = ident(&self.name)?;
        let object = format!("_circt_object_{name}");
        writeln!(ports, "    output {name}: Inst<{}>", self.class_name).unwrap();
        writeln!(body, "    object {object} of {}", self.class_name).unwrap();
        for (key, field) in &self.fields {
            writeln!(
                body,
                "    propassign {object}._arg_{key}, {}",
                field.value()?
            )
            .unwrap();
        }
        writeln!(body, "    propassign {name}, {object}").unwrap();
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyOp {
    IntegerAdd,
    IntegerMul,
    IntegerShr,
    IntegerShl,
    IntegerAnd,
    IntegerOr,
    IntegerNot,
    ListConcat,
    ListContains,
    StringConcat,
    PropEq,
    BoolAnd,
    BoolOr,
    BoolXor,
}

fn comparable(ty: &str) -> bool {
    matches!(ty, "Integer" | "String" | "Bool") || ty.starts_with("Inst<")
}

impl PropertyOp {
    fn check(self, args: &[Property]) -> Result<(&'static str, String)> {
        let arity = if matches!(self, Self::IntegerNot) {
            1
        } else {
            2
        };
        if args.len() != arity {
            return Err(format!("{self:?} needs {arity} property operands"));
        }
        let left = args[0].ty()?;
        let right = args[arity - 1].ty()?;
        if matches!(self, Self::ListContains) {
            if left != format!("List<{right}>") || !comparable(&right) {
                return Err(format!("Cannot look for {right} in {left}"));
            }
            return Ok(("list_contains", "Bool".into()));
        }
        if left != right {
            return Err(format!(
                "Expected matching operands for {self:?}, got {left} and {right}"
            ));
        }
        let (name, operand) = match self {
            Self::IntegerAdd => ("integer_add", "Integer"),
            Self::IntegerMul => ("integer_mul", "Integer"),
            Self::IntegerShr => ("integer_shr", "Integer"),
            Self::IntegerShl => ("integer_shl", "Integer"),
            Self::IntegerAnd => ("integer_and", "Integer"),
            Self::IntegerOr => ("integer_or", "Integer"),
            Self::IntegerNot => ("integer_not", "Integer"),
            Self::BoolAnd => ("bool_and", "Bool"),
            Self::BoolOr => ("bool_or", "Bool"),
            Self::BoolXor => ("bool_xor", "Bool"),
            Self::StringConcat => ("string_concat", "String"),
            Self::ListConcat if left.starts_with("List<") => return Ok(("list_concat", left)),
            Self::PropEq if comparable(&left) => return Ok(("prop_eq", "Bool".into())),
            _ => return Err(format!("Invalid operand {left} for {self:?}")),
        };
        if left != operand {
            return Err(format!("{name} requires {operand}, got {left}"));
        }
        Ok((name, left))
    }

    fn render(self, args: &[Property]) -> Result<String> {
        let (name, _) = self.check(args)?;
        if matches!(self, Self::ListContains) {
            // firtool 1.162 cannot parse list_contains. All v2 lists have
            // known elements, so use a balanced tree of typed comparisons.
            let mut values = Vec::new();
            args[0].elements(&mut values)?;
            return any_equal(&values, &args[1].value()?);
        }
        // This firtool can lower arithmetic to OM, but integer bitwise
        // operations must fold in the FIRRTL dialect. Supply their
        // (always static) operands as arbitrary-precision integers.
        let operands = match self {
            Self::IntegerAnd | Self::IntegerOr | Self::IntegerNot => args
                .iter()
                .map(|p| p.integer().map(|v| format!("Integer({v})")))
                .collect::<Result<Vec<_>>>()?,
            Self::IntegerShr | Self::IntegerShl => {
                vec![args[0].value()?, format!("Integer({})", args[1].shift()?)]
            }
            _ => args
                .iter()
                .map(Property::value)
                .collect::<Result<Vec<_>>>()?,
        };
        Ok(format!("{name}({})", operands.join(", ")))
    }
}

impl Property {
    fn shift(&self) -> Result<usize> {
        self.integer()?
            .to_usize()
            .filter(|by| *by <= 1_048_576)
            .ok_or_else(|| "Invalid property shift".into())
    }

    fn integer(&self) -> Result<BigInt> {
        use PropertyOp::*;
        match self {
            Self::Integer { value } => crate::common::integer(value),
            Self::Expression { op, args } if op.check(args)?.1 == "Integer" => {
                let n = args[0].integer()?;
                Ok(match op {
                    IntegerAdd => n + args[1].integer()?,
                    IntegerMul => n * args[1].integer()?,
                    IntegerShl => n << args[1].shift()?,
                    IntegerShr => n >> args[1].shift()?,
                    IntegerAnd => n & args[1].integer()?,
                    IntegerOr => n | args[1].integer()?,
                    IntegerNot => !n,
                    _ => return Err("Expected integer property operation".into()),
                })
            }
            _ => Err("Expected integer property".into()),
        }
    }

    fn elements<'a>(&'a self, values: &mut Vec<&'a Self>) -> Result<()> {
        match self {
            Self::List { items } => values.extend(items),
            Self::Expression {
                op: PropertyOp::ListConcat,
                args,
            } => {
                for arg in args {
                    arg.elements(values)?;
                }
            }
            _ => return Err("Expected property list".into()),
        }
        Ok(())
    }
}

fn any_equal(values: &[&Property], rhs: &str) -> Result<String> {
    match values {
        [] => Err("Empty untyped property list".into()),
        [one] => Ok(format!("prop_eq({}, {rhs})", one.value()?)),
        many => {
            let (left, right) = many.split_at(many.len() / 2);
            Ok(format!(
                "bool_or({}, {})",
                any_equal(left, rhs)?,
                any_equal(right, rhs)?
            ))
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyAssertion {
    pub condition: Property,
    pub message: Property,
    pub loc: Option<Origin>,
}

impl PropertyAssertion {
    pub(super) fn emit(&self, body: &mut String, files: &mut IndexSet<String>) -> Result<()> {
        if self.condition.ty()? != "Bool" || self.message.ty()? != "String" {
            return Err("propassert expects Bool condition and String message".into());
        }
        writeln!(
            body,
            "    propassert {}, {}{}",
            self.condition.value()?,
            self.message.value()?,
            location(files, &self.loc)?
        )
        .unwrap();
        Ok(())
    }
}

// Resolve paths after specialization. The same generator may be used
// under several circuit tops and with different module names.
struct PropertyScope<'a> {
    module: &'a str,
    top: &'a str,
    signals: HashSet<&'a str>,
    classes: IndexMap<&'a str, &'a str>,
}
impl PropertyScope<'_> {
    fn resolve(&self, property: &mut Property) -> Result<()> {
        match property {
            Property::LocalPath { signal } => {
                if !self.signals.contains(signal.as_str()) {
                    return Err(format!("Unknown property target {}.{signal}", self.module));
                }
                *property = Property::Path {
                    value: format!("OMReferenceTarget:~{}|{}>{}", self.top, self.module, signal),
                };
            }
            Property::Reference { name, class_name } => {
                if self.classes.get(name.as_str()).copied() != Some(class_name.as_str()) {
                    return Err(format!(
                        "Expected a preceding {class_name} object named {name} in {}",
                        self.module
                    ));
                }
            }
            Property::Expression { args, .. } | Property::List { items: args } => {
                for arg in args {
                    self.resolve(arg)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}

impl Module {
    pub(super) fn resolve_properties(&mut self, top: &str) -> Result<()> {
        if self.objects.is_empty() && self.property_assertions.is_empty() {
            return Ok(());
        }
        use Operation::*;
        let signals = self
            .items
            .iter()
            .filter_map(|i| match &i.operation {
                Input { name, .. }
                | Output { name, .. }
                | Reg { name, .. }
                | Wire { name, .. }
                | Node { name, .. }
                | Memory { name, .. }
                | Instance { name, .. }
                | Choice { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        let mut scope = PropertyScope {
            module: &self.name,
            top,
            signals,
            classes: IndexMap::new(),
        };
        for object in &mut self.objects {
            for field in object.fields.values_mut() {
                scope.resolve(field)?;
            }
            scope.classes.insert(&object.name, &object.class_name);
        }
        for check in &mut self.property_assertions {
            scope.resolve(&mut check.condition)?;
            scope.resolve(&mut check.message)?;
        }
        Ok(())
    }
}
