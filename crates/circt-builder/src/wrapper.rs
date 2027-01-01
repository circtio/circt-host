//! Bind a new top around existing fixed hardware. Only the declarations
//! are emitted here. Linking retains the original implementations verbatim.
use crate::normalize::{check_names, uint, Interface};
use crate::typed::{self, External, Item, Operation, Type};
use crate::{assemble, Circuit, Direction, Emission, Module, Width};

#[derive(Debug, Clone, Copy)]
pub enum ExternalType {
    UInt(Width),
    Clock,
}

#[derive(Debug, Clone)]
pub struct ExternalPort {
    pub name: String,
    pub direction: Direction,
    pub ty: ExternalType,
}

/// Construct FIRRTL with external declarations for the original verified
/// modules. Clocks are explicitly converted at the integer frontend boundary.
pub fn emit_wrapper(
    module: Module,
    declarations: Vec<(String, Vec<ExternalPort>)>,
) -> Result<Emission, String> {
    check_names(
        declarations.iter().map(|(name, _)| name.as_str()),
        "dependency",
    )?;
    let mut stubs = vec![];
    let mut interfaces = Vec::new();
    for (name, ports) in declarations {
        let mut pins = Module::new(&name);
        let mut clocks = std::collections::HashSet::new();
        let mut stub = typed::Module {
            name: name.clone(),
            external: Some(External {
                defname: name,
                inline: None,
                parameters: Default::default(),
            }),
            ..Default::default()
        };
        for port in ports {
            let (width, ty) = match port.ty {
                ExternalType::UInt(width) => (width, uint(width)),
                ExternalType::Clock => {
                    clocks.insert(port.name.clone());
                    (1, Type::Clock)
                }
            };
            pins.port(&port.name, port.direction, width);
            let operation = match port.direction {
                Direction::In => Operation::Input {
                    name: port.name,
                    r#type: ty,
                },
                Direction::Out => Operation::Output {
                    name: port.name,
                    r#type: ty,
                },
            };
            stub.items.push(Item {
                operation,
                loc: None,
            });
        }
        stubs.push(stub);
        let mut interface = Interface::new(&pins)?;
        interface.clocks = clocks;
        interfaces.push(interface);
    }
    let top = module.name.clone();
    let part = Circuit::new(&top, vec![module]).render(interfaces, stubs)?;
    let header = assemble(&top, &part.interfaces, &part.annotations)?;
    Ok(Emission {
        firrtl: header + &part.body,
        files: part.files,
        latches: part.latches,
    })
}
