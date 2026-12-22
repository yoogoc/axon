use axon_axi::check_compatibility;
use std::{fs, path::Path};

pub fn check(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args.len() != 3 || args[1] != "--baseline" {
        return Err("usage: cargo xtask axi-check <current.idl> --baseline <baseline.idl>".into());
    }
    let baseline = axon_axi::parse_and_validate(&fs::read_to_string(Path::new(&args[2]))?)
        .map_err(|_| "invalid baseline AXI schema")?;
    let current = axon_axi::parse_and_validate(&fs::read_to_string(Path::new(&args[0]))?)
        .map_err(|_| "invalid current AXI schema")?;
    check_compatibility(&baseline, &current).map_err(|_| "incompatible AXI schema".into())
}
