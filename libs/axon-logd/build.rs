use std::{env, fs, path::PathBuf};

fn main() {
    let path = "../../axi/axon.log.axi";
    println!("cargo:rerun-if-changed={path}");
    let document = axon_axi::parse_and_validate(&fs::read_to_string(path).unwrap()).unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("Sink.rs"), document.generate_rust("Sink").unwrap()).unwrap();
}
