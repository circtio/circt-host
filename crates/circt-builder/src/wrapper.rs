//! Bind a new top around existing fixed hardware. Only the declarations
//! are emitted here. Linking retains the original implementations verbatim.
use crate::emit::{check_names, Interface};
use crate::{assemble, Circuit, Direction, Emission, Module, Width};
use std::fmt::Write;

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
    let mut stubs = String::new();
    let mut interfaces = Vec::new();
    for (name, ports) in declarations {
        let mut stub = Module::new(&name);
        let mut clocks = std::collections::HashSet::new();
        writeln!(stubs, "  extmodule {name}:").unwrap();
        for port in ports {
            let dir = match port.direction {
                Direction::In => "input",
                Direction::Out => "output",
            };
            let (width, ty) = match port.ty {
                ExternalType::UInt(width) => (width, format!("UInt<{width}>")),
                ExternalType::Clock => {
                    clocks.insert(port.name.clone());
                    (1, "Clock".to_string())
                }
            };
            writeln!(stubs, "    {dir} {}: {ty}", port.name).unwrap();
            stub.port(port.name, port.direction, width);
        }
        writeln!(stubs, "    defname = {name}\n").unwrap();
        let mut interface = Interface::new(&stub)?;
        interface.clocks = clocks;
        interfaces.push(interface);
    }
    let top = module.name.clone();
    let part = Circuit::new(&top, vec![module]).render(interfaces)?;
    let header = assemble(&top, &part.interfaces, &part.annotations)?;
    Ok(Emission {
        firrtl: header + &stubs + &part.body,
        files: part.files,
        latches: part.latches,
    })
}
