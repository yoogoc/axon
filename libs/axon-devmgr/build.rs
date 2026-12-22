use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=../../axi/axon.dev.axi");
    let document = axon_axi::parse_and_validate(include_str!("../../axi/axon.dev.axi")).unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(
        out.join("Manager.rs"),
        document.generate_rust("Manager").unwrap(),
    )
    .unwrap();
}
