use std::{env, path::PathBuf, process::Command};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Boot,
    Minimal,
    Server,
}

impl Profile {
    pub fn parse(name: &str) -> Result<Self, Box<dyn std::error::Error>> {
        match name {
            "boot" => Ok(Self::Boot),
            "minimal" => Ok(Self::Minimal),
            "server" => Ok(Self::Server),
            _ => Err("unknown profile".into()),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Minimal => "minimal",
            Self::Server => "server",
        }
    }
}

#[derive(Debug)]
pub struct Options {
    pub accel: String,
    pub smp: u16,
    pub memory: String,
    pub gdb: bool,
    pub release: bool,
    pub cmdline: String,
    pub profile: Profile,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self, Box<dyn std::error::Error>> {
        let mut result = Self {
            accel: if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                "hvf"
            } else {
                "tcg"
            }
            .into(),
            smp: 1,
            memory: "2G".into(),
            gdb: false,
            release: false,
            cmdline: "log=debug".into(),
            profile: Profile::Boot,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--gdb" => result.gdb = true,
                "--release" => result.release = true,
                "--cmdline" => {
                    result.cmdline = args.next().ok_or("--cmdline requires a value")?.clone();
                    if result.cmdline.contains(['\n', '\r', '\0']) {
                        return Err("invalid command line".into());
                    }
                }
                "--accel" => {
                    result.accel = args.next().ok_or("--accel requires hvf or tcg")?.clone();
                    if !matches!(result.accel.as_str(), "hvf" | "tcg") {
                        return Err("unsupported accelerator".into());
                    }
                }
                "--smp" => {
                    result.smp = args.next().ok_or("--smp requires a CPU count")?.parse()?;
                    if result.smp == 0 {
                        return Err("--smp must be positive".into());
                    }
                }
                "--mem" => result.memory = args.next().ok_or("--mem requires a size")?.clone(),
                _ => return Err(format!("unknown option: {arg}").into()),
            }
        }
        if result.gdb {
            result.accel = "tcg".into();
        }
        Ok(result)
    }
}

fn network_arg(profile: Profile) -> &'static str {
    if profile == Profile::Server {
        "nic,model=virtio"
    } else {
        "none"
    }
}

pub fn command(options: &Options) -> Result<Command, Box<dyn std::error::Error>> {
    let firmware = env::var_os("AXON_EDK2")
        .map(PathBuf::from)
        .or_else(|| {
            [
                "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
                "/usr/share/AAVMF/AAVMF_CODE.fd",
                "/usr/share/qemu-efi-aarch64/QEMU_EFI.fd",
            ]
            .iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
        })
        .ok_or("UEFI firmware not found; set AXON_EDK2")?;
    if !firmware.is_file() {
        return Err("AXON_EDK2 does not name a firmware file".into());
    }
    let mut command = Command::new("qemu-system-aarch64");
    command
        .args([
            "-machine",
            "virt,gic-version=3,virtualization=off,acpi=off",
            "-accel",
            &options.accel,
            "-cpu",
            if options.accel == "hvf" {
                "host"
            } else {
                "cortex-a72"
            },
            "-smp",
            &options.smp.to_string(),
            "-m",
            &options.memory,
            "-bios",
        ])
        .arg(firmware)
        .args([
            "-drive",
            "if=none,id=esp,format=raw,readonly=on,file=fat:target/esp",
            "-device",
            "virtio-blk-pci,drive=esp",
            "-nographic",
            "-monitor",
            "none",
            "-no-reboot",
            // The server profile exposes the emulated NIC; boot/minimal stay
            // offline so their device set remains deterministic.
            "-net",
            network_arg(options.profile),
            // edk2 otherwise waits five seconds before its default boot entry.
            "-boot",
            "menu=on,splash-time=0",
        ]);
    if options.gdb {
        command.args(["-s", "-S"]);
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::{Options, Profile};

    #[test]
    fn parses_profiles() {
        assert_eq!(Profile::parse("boot").unwrap(), Profile::Boot);
        assert_eq!(Profile::parse("minimal").unwrap(), Profile::Minimal);
        assert_eq!(Profile::parse("server").unwrap(), Profile::Server);
        assert_eq!(Profile::Server.name(), "server");
        assert!(Profile::parse("unknown").is_err());
    }
    fn parse(args: &[&str]) -> Result<Options, Box<dyn std::error::Error>> {
        Options::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }
    #[test]
    fn profile_network_selection() {
        assert_eq!(super::network_arg(Profile::Boot), "none");
        assert_eq!(super::network_arg(Profile::Minimal), "none");
        assert_eq!(super::network_arg(Profile::Server), "nic,model=virtio");
    }
    #[test]
    fn gdb_always_uses_tcg_regardless_of_argument_order() {
        for args in [["--gdb", "--accel", "hvf"], ["--accel", "hvf", "--gdb"]] {
            assert_eq!(parse(&args).unwrap().accel, "tcg");
        }
    }
    #[test]
    fn rejects_invalid_options() {
        for args in [
            &["--smp", "0"][..],
            &["--accel", "kvm"],
            &["--mem"],
            &["--wat"],
        ] {
            assert!(parse(args).is_err());
        }
    }
}
