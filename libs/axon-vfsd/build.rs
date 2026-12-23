use std::{env, fs, path::PathBuf};

fn main() {
    let fs = axon_axi::parse_and_validate(include_str!("../../axi/axon.fs.axi")).unwrap();
    let source = fs.generate_rust_types(&["MountConfig"], &[]).unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("mounts.rs"), source).unwrap();
}
