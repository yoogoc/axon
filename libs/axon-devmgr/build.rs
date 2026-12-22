mod driver_manifest;

use axon_virtio::drivers::{BLOCK_DEVICE_ID, CONSOLE_DEVICE_ID, NET_DEVICE_ID, RNG_DEVICE_ID};
use std::{env, fs, path::PathBuf};

// Closed inventory: neither bundle data nor new files in drivers/ can add drivers.
macro_rules! builtin {
    ($name:literal, $id:expr) => {
        (
            concat!("@axon/", $name),
            $id,
            include_str!(concat!("drivers/", $name, ".toml")),
        )
    };
}

fn main() {
    println!("cargo:rerun-if-changed=../../axi/axon.dev.axi");
    let document = axon_axi::parse_and_validate(include_str!("../../axi/axon.dev.axi")).unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for protocol in ["Manager", "Entropy"] {
        fs::write(
            out.join(format!("{protocol}.rs")),
            document.generate_rust(protocol).unwrap(),
        )
        .unwrap();
    }

    println!("cargo:rerun-if-changed=drivers");
    let drivers = driver_manifest::compile([
        builtin!("virtio-blk", BLOCK_DEVICE_ID),
        builtin!("virtio-console", CONSOLE_DEVICE_ID),
        builtin!("virtio-net", NET_DEVICE_ID),
        builtin!("virtio-rng", RNG_DEVICE_ID),
    ])
    .unwrap_or_else(|e| panic!("invalid driver manifest: {e}"));
    fs::write(out.join("drivers.rs"), drivers).unwrap();
}
