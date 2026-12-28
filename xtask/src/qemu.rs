use std::{env, path::PathBuf, process::Command};

pub use axon_realmd::Profile;

fn qemu_path(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        let text = path.to_string_lossy();
        let bytes = text.as_bytes();
        if bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            let rest = text[3..].replace('\\', "/");
            return PathBuf::from(format!("/mnt/{drive}/{rest}"));
        }
    }
    path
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
    pub journal: Option<String>,
    pub fat_root: bool,
    pub echo_port: Option<std::num::NonZeroU16>,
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
            journal: None,
            fat_root: false,
            echo_port: None,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--gdb" => result.gdb = true,
                "--release" => result.release = true,
                "--echo-port" => {
                    result.echo_port = Some(
                        args.next()
                            .ok_or("--echo-port requires a TCP port")?
                            .parse()?,
                    );
                }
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

fn add_devices(
    command: &mut Command,
    profile: Profile,
    fat_root: bool,
    echo_port: Option<std::num::NonZeroU16>,
    peer: Option<u16>,
) {
    // The PCI ESP is firmware-only. Guest drivers use modern MMIO transports.
    command.args([
        "-global",
        "virtio-mmio.force-legacy=false",
        "-device",
        "virtio-rng-device",
    ]);
    if profile != Profile::Boot {
        command.args([
            "-drive",
            if fat_root {
                "if=none,id=root,format=raw,readonly=on,file=target/axon-root.fat16"
            } else {
                "if=none,id=root,format=raw,readonly=on,file=target/axon-root.ext4"
            },
            "-device",
            "virtio-blk-device,drive=root,serial=AXON-ROOT-01",
            // Keep firmware/PL011 output, but give the last mux frontend (ash) input.
            "-chardev",
            "stdio,id=terminal,mux=on,signal=off",
            "-serial",
            "chardev:terminal",
            "-device",
            "virtio-serial-device,id=console",
            "-device",
            "virtconsole,bus=console.0,chardev=terminal",
        ]);
    }
    if profile == Profile::Server {
        let mut backend = match peer {
            Some(port) => format!("socket,id=lan,listen=127.0.0.1:{port}"),
            None => String::from("user,id=lan"),
        };
        if let Some(port) = echo_port {
            backend.push_str(&format!(",hostfwd=tcp:127.0.0.1:{port}-:7"));
        }
        command.args([
            "-netdev",
            &backend,
            "-device",
            "virtio-net-device,netdev=lan",
        ]);
    } else {
        command.args(["-nic", "none"]);
    }
}

pub fn command(options: &Options) -> Result<Command, Box<dyn std::error::Error>> {
    command_with_peer(options, None)
}

pub fn command_with_peer(
    options: &Options,
    peer: Option<u16>,
) -> Result<Command, Box<dyn std::error::Error>> {
    if peer.is_some()
        && (options.profile != Profile::Server || options.echo_port.is_some() || peer == Some(0))
    {
        return Err("isolated Ethernet requires Server without forwarding".into());
    }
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
    let firmware = qemu_path(firmware);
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
            "-audio",
            "none",
            "-monitor",
            "none",
            "-no-reboot",
            // edk2 otherwise waits five seconds before its default boot entry.
            "-boot",
            "menu=on,splash-time=0",
        ]);
    if options.echo_port.is_some() && options.profile != Profile::Server {
        return Err("--echo-port requires --profile server".into());
    }
    // QEMU virt assigns MMIO slots in descending order; the guest probes in
    // ascending order. Require RO on the first disk and FLUSH on the second.
    if options.profile != Profile::Boot {
        let path = options.journal.as_ref().ok_or("missing journal image")?;
        command.args([
            "-drive",
            &format!(
                "if=none,id=journal,format=raw,file={}",
                qemu_path(PathBuf::from(path)).display()
            ),
            "-device",
            "virtio-blk-device,drive=journal",
        ]);
    }
    add_devices(
        &mut command,
        options.profile,
        options.fat_root,
        options.echo_port,
        peer,
    );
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
        assert_eq!(axon_realmd::parse_profile("boot").unwrap(), Profile::Boot);
        assert_eq!(
            axon_realmd::parse_profile("minimal").unwrap(),
            Profile::Minimal
        );
        assert_eq!(
            axon_realmd::parse_profile("server").unwrap(),
            Profile::Server
        );
        assert_eq!(Profile::Server.name(), "server");
        assert!(axon_realmd::parse_profile("unknown").is_err());
    }
    fn parse(args: &[&str]) -> Result<Options, Box<dyn std::error::Error>> {
        Options::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }
    #[test]
    fn profile_network_selection() {
        for profile in [Profile::Boot, Profile::Minimal, Profile::Server] {
            let mut command = std::process::Command::new("qemu-system-aarch64");
            super::add_devices(&mut command, profile, false, None, None);
            let has = |value: &str| command.get_args().any(|arg| arg == value);
            assert!(has("virtio-mmio.force-legacy=false"));
            assert!(has("virtio-rng-device"));
            assert_eq!(
                has("virtio-blk-device,drive=root,serial=AXON-ROOT-01"),
                profile != Profile::Boot
            );
            assert_eq!(
                has("virtconsole,bus=console.0,chardev=terminal"),
                profile != Profile::Boot
            );
            assert_eq!(has("chardev:terminal"), profile != Profile::Boot);
            assert_eq!(
                has("virtio-net-device,netdev=lan"),
                profile == Profile::Server
            );
            assert_eq!(has("user,id=lan"), profile == Profile::Server);
            assert_eq!(has("none"), profile != Profile::Server);
        }
    }
    #[test]
    fn gdb_always_uses_tcg_regardless_of_argument_order() {
        for args in [["--gdb", "--accel", "hvf"], ["--accel", "hvf", "--gdb"]] {
            assert_eq!(parse(&args).unwrap().accel, "tcg");
        }
    }
    #[test]
    fn forwards_echo_only_on_loopback() {
        let port = parse(&["--echo-port", "17007"]).unwrap().echo_port;
        let mut command = std::process::Command::new("qemu-system-aarch64");
        super::add_devices(&mut command, Profile::Server, false, port, None);
        assert!(
            command
                .get_args()
                .any(|arg| arg == "user,id=lan,hostfwd=tcp:127.0.0.1:17007-:7")
        );
        for bad in ["0", "65536", "7,hostfwd=tcp::8-:8"] {
            assert!(parse(&["--echo-port", bad]).is_err());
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
