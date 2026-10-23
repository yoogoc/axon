use std::{env, path::Path, process::Command};

const TARGET: &str = "aarch64-unknown-none-softfloat";

fn main() {
    if let Err(error) = run() {
        eprintln!("xtask: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())?;
    let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("build") if args[1..].iter().all(|arg| arg == "--release") => {
            let mut command = Command::new("rustup");
            command.args([
                "run",
                "nightly-2026-10-01",
                "cargo",
                "build",
                "-p",
                "axon-kernel",
                "--target",
                TARGET,
            ]);
            if args.iter().any(|arg| arg == "--release") {
                command.arg("--release");
            }
            if !command.status()?.success() {
                return Err("kernel build failed".into());
            }
        }
        _ => return Err("usage: cargo xtask build [--release]".into()),
    }
    Ok(())
}
