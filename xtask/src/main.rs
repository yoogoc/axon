use std::{env, path::Path, process::Command};

mod axi;
mod bootfs;
mod bundles;
mod check_arch;
mod image;
mod journal;
mod manifest;
mod qemu;
mod server;
mod symbolize;
mod test;

const TARGET: &str = "aarch64-unknown-none-softfloat";

fn main() {
    if let Err(error) = run() {
        eprintln!("xtask: {error}");
        let status = error
            .downcast_ref::<test::TestFailures>()
            .map_or(1, |failures| failures.0.clamp(1, 255) as i32);
        std::process::exit(status);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())?;
    let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("build") if args[1..].iter().all(|arg| arg == "--release") => {
            build(args.iter().any(|arg| arg == "--release"))?;
        }
        Some("run") => {
            let mut run_args = args[1..].to_vec();
            let profile = if let Some(index) = run_args.iter().position(|arg| arg == "--profile") {
                if index + 1 >= run_args.len() {
                    return Err("--profile requires boot|minimal|server".into());
                }
                let profile = axon_realmd::parse_profile(&run_args[index + 1])
                    .map_err(|_| "unknown profile; expected boot|minimal|server")?;
                run_args.drain(index..=index + 1);
                profile
            } else {
                qemu::Profile::Boot
            };
            let patch = if let Some(index) = run_args.iter().position(|arg| arg == "--patch") {
                let path = run_args.get(index + 1).filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or("--patch requires a YAML path")?.clone();
                run_args.drain(index..=index + 1);
                Some(path)
            } else {
                None
            };
            let composition = if let Some(index) = run_args.iter().position(|arg| arg == "--composition") {
                let path = run_args.get(index + 1).filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or("--composition requires a YAML path")?;
                let source = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
                run_args.drain(index..=index + 1);
                Some(source)
            } else {
                None
            };
            let mut options = qemu::Options::parse(&run_args)?;
            options.profile = profile;
            if profile != qemu::Profile::Boot && !run_args.iter().any(|arg| arg == "--cmdline") {
                // Do not print the debug timer tick over the interactive prompt.
                options.cmdline = "log=info".into();
            }
            build(options.release)?;
            image::prepare_composition(options.release, &options.cmdline, profile, composition.as_deref().unwrap_or_else(|| bundles::profile_source(profile)), patch.as_deref().map(Path::new))?;
            if profile != qemu::Profile::Boot {
                let path = if let Some(source) = &composition {
                    use sha2::{Digest, Sha256};
                    format!("target/axon-{}-{:x}.journal", profile.name(), Sha256::digest(source.as_bytes()))
                } else {
                    format!("target/axon-{}.journal", profile.name())
                };
                journal::provision(&path, false)?;
                options.journal = Some(path);
            }
            if !qemu::command(&options)?.status()?.success() {
                return Err("QEMU failed".into());
            }
        }
        Some("test") => test::run(&args[1..])?,
        Some("test-plugins") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_plugins(args.len() == 2)?,
        Some("test-devices") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_devices(args.len() == 2)?,
        Some("test-builtin-interceptors") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_builtin_interceptors(args.len() == 2)?,
        Some("test-mounts") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_mounts(args.len() == 2)?,
        Some("test-mount-profiles") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_mount_profiles(args.len() == 2)?,
        Some("test-file-owners") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_file_owners(args.len() == 2)?,
        Some("test-tmp-storage") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_tmp_storage(args.len() == 2)?,
        Some("test-shared-writers") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_shared_writers(args.len() == 2)?,
        Some("test-vfsd-recovery") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_vfsd_recovery(args.len() == 2)?,
        Some("test-rollover") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_rollover(args.len() == 2)?,
        Some("test-network") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::test_network(args.len() == 2)?,
        Some("test-server") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => server::run(args.len() == 2)?,
        Some("check-arch") if args.len() == 1 => check_arch::run()?,
        Some("axi-check") => axi::check(&args[1..])?,
        Some("manifest") if args.len() == 3 => manifest::run(&args[1], &args[2])?,
        Some("clean") if args.len() == 1 => {
            for path in ["target/esp", "target/limine"] {
                match std::fs::remove_dir_all(path) {
                    Ok(()) => println!("Removed {path}"),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Some("symbolize") if args.len() == 1 || (args.len() == 2 && args[1] == "--release") => symbolize::run(args.len() == 2)?,
        _ => return Err("usage: cargo xtask build [--release] | run [--profile boot|minimal|server] [--composition file.yml] [--patch file.yml] [--echo-port PORT] [--accel hvf|tcg] [--smp N] [--mem 2G] [--gdb] [--release] | test-server [--release] | test-network [--release] | test-devices [--release] | test-plugins [--release] | test-builtin-interceptors [--release] | test-mounts [--release] | test-rollover [--release] | test [--release] [--accel tcg|hvf] [--inject-failure] [--wall-clock] | symbolize [--release] | check-arch | manifest <plugin.toml> <output> | clean".into()),
    }
    Ok(())
}

fn build(release: bool) -> Result<(), Box<dyn std::error::Error>> {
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
    if release {
        command.arg("--release");
    }
    if !command.status()?.success() {
        return Err("kernel build failed".into());
    }
    Ok(())
}
