use axon_axi::check_compatibility;
use std::{fs, path::Path};

pub fn check(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args.len() < 3 || args[1] != "--baseline" {
        return Err("usage: cargo xtask axi-check <current.idl> --baseline <baseline.idl> [--markdown <out>] [--json <out>]".into());
    }
    let baseline = axon_axi::parse_and_validate(&fs::read_to_string(Path::new(&args[2]))?)
        .map_err(|_| "invalid baseline AXI schema")?;
    let current = axon_axi::parse_and_validate(&fs::read_to_string(Path::new(&args[0]))?)
        .map_err(|_| "invalid current AXI schema")?;
    check_compatibility(&baseline, &current).map_err(|_| "incompatible AXI schema")?;
    let mut index = 3;
    while index < args.len() {
        let flag = args[index].as_str();
        let output = args.get(index + 1).ok_or("missing output path")?;
        let protocol = current.protocols.first().ok_or("schema has no protocols")?;
        match flag {
            "--markdown" => fs::write(
                output,
                current
                    .to_markdown(&protocol.name)
                    .ok_or("unknown protocol")?,
            )?,
            "--json" => fs::write(
                output,
                current
                    .to_json_schema(&protocol.name)
                    .ok_or("unknown protocol")?,
            )?,
            "--rust" => fs::write(
                output,
                current
                    .generate_rust(&protocol.name)
                    .ok_or("unknown protocol")?,
            )?,
            _ => return Err("unknown axi-check option".into()),
        }
        index += 2;
    }
    Ok(())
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
        let markdown = dir.join("schema.md");
        let json = dir.join("schema.json");
        let rust = dir.join("schema.rs");
        let args = vec![
            current.to_string_lossy().into_owned(),
            "--baseline".into(),
            base.to_string_lossy().into_owned(),
            "--markdown".into(),
            markdown.to_string_lossy().into_owned(),
            "--json".into(),
            json.to_string_lossy().into_owned(),
            "--rust".into(),
            rust.to_string_lossy().into_owned(),
        ];
        assert!(check(&args).is_ok());
        assert!(fs::read_to_string(markdown).unwrap().contains("# S"));
        assert!(
            fs::read_to_string(json)
                .unwrap()
                .contains("\"title\":\"S\"")
        );
        assert!(fs::read_to_string(rust).unwrap().contains("trait SServer"));
        let _ = fs::remove_dir_all(dir);
    }
}
