use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let realm = axon_axi::parse_and_validate(include_str!("../../axi/axon.realm.axi")).unwrap();
    for (package, protocols) in [
        ("events", &["Bus", "Subscriber"][..]),
        ("journal", &["Journal"][..]),
        ("realm", &["Manager"][..]),
        ("sysgraph", &["Graph"][..]),
    ] {
        let path = format!("../../axi/axon.{package}.axi");
        println!("cargo:rerun-if-changed={path}");
        let document = axon_axi::parse_and_validate(&fs::read_to_string(path).unwrap()).unwrap();
        for protocol in protocols {
            fs::write(
                out.join(format!("{protocol}.rs")),
                document
                    .generate_rust_with_imports(protocol, &[&realm])
                    .unwrap(),
            )
            .unwrap();
        }
    }
}
