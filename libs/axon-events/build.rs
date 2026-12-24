use std::{env, fs, path::PathBuf};

fn main() {
    let events = axon_axi::parse_and_validate(include_str!("../../axi/axon.events.axi")).unwrap();
    let realm = axon_axi::parse_and_validate(include_str!("../../axi/axon.realm.axi")).unwrap();
    let names = [
        "ServiceAdded",
        "ServiceRemoved",
        "ServiceRebound",
        "StateChanged",
        "PatchApplied",
        "FsMounted",
        "LinkUp",
        "LinkDown",
        "DeviceAdded",
        "DeviceRemoved",
    ];
    let source = events.generate_rust_types(&names, &[&realm]).unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("system.rs"), source).unwrap();
}
