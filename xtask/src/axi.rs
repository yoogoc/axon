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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn accepts_compatible_idl_files() {
        let dir = std::env::temp_dir().join(format!("axon-axi-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("base.idl");
        let current = dir.join("current.idl");
        fs::write(&base, "package p @1; protocol S { ping(); }").unwrap();
        fs::write(&current, "package p @1; protocol S { ping(); extra(); }").unwrap();
        let args = vec![
            current.to_string_lossy().into_owned(),
            "--baseline".into(),
            base.to_string_lossy().into_owned(),
        ];
        assert!(check(&args).is_ok());
        let _ = fs::remove_dir_all(dir);
    }
}
