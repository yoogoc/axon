use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=../axi");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut files: Vec<_> = fs::read_dir("../axi")
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "axi"))
        .collect();
    files.sort();
    let docs: Vec<_> = files
        .iter()
        .map(|p| {
            axon_axi::parse_and_validate(&fs::read_to_string(p).unwrap())
                .unwrap_or_else(|err| panic!("{}: {err:?}", p.display()))
        })
        .collect();
    let imports: Vec<_> = docs.iter().collect();
    let mut modules = String::new();
    for doc in &docs {
        for protocol in &doc.protocols {
            let name = &protocol.name;
            let code = doc
                .generate_rust_with_imports(name, &imports)
                .unwrap_or_else(|| panic!("cannot generate {}.{name}", doc.package));
            let module = format!(
                "{}_{}",
                doc.package.replace('.', "_"),
                name.to_ascii_lowercase()
            );
            assert!(
                module
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            );
            fs::write(out.join(format!("{module}.rs")), code).unwrap();
            modules.push_str(&format!(
                "pub mod {module} {{ include!(concat!(env!(\"OUT_DIR\"), \"/{module}.rs\")); }}\n"
            ));
        }
    }
    fs::write(out.join("bindings.rs"), modules).unwrap();
}
