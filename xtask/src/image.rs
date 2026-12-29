use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command};

const VERSION: &str = "12.9.4";
const SHA256: &str = "847334bc4bc142de996fbd132806b89ed73ac9ab34dbc1e90cfebf1fcc68c2b1";

pub fn prepare(
    release: bool,
    cmdline: &str,
    profile: super::qemu::Profile,
) -> Result<(), Box<dyn std::error::Error>> {
    prepare_with_patch(release, cmdline, profile, None)
}

pub fn prepare_recovery(
    release: bool,
    cmdline: &str,
    profile: super::qemu::Profile,
) -> Result<(), Box<dyn std::error::Error>> {
    build_image(
        release,
        cmdline,
        profile,
        crate::bundles::profile_source(profile),
        None,
        ImageMode::Recovery,
    )
}

pub fn prepare_with_patch(
    release: bool,
    cmdline: &str,
    profile: super::qemu::Profile,
    patch: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    prepare_composition(
        release,
        cmdline,
        profile,
        crate::bundles::profile_source(profile),
        patch,
    )
}

pub fn prepare_composition(
    release: bool,
    cmdline: &str,
    profile: super::qemu::Profile,
    source: &str,
    patch: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    build_image(
        release,
        cmdline,
        profile,
        source,
        patch,
        ImageMode::Standard,
    )
}

pub fn prepare_devices(
    release: bool,
    cmdline: &str,
    profile: super::qemu::Profile,
) -> Result<(), Box<dyn std::error::Error>> {
    build_image(
        release,
        cmdline,
        profile,
        crate::bundles::profile_source(profile),
        None,
        ImageMode::Driver,
    )
}

#[derive(Clone, Copy)]
enum ImageMode {
    Standard,
    Driver,
    Recovery,
}

fn build_image(
    release: bool,
    cmdline: &str,
    profile: super::qemu::Profile,
    source: &str,
    patch: Option<&Path>,
    mode: ImageMode,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_driver = matches!(mode, ImageMode::Driver);
    let composition = crate::bundles::compose(profile, source)?;
    let realm_patch = &composition.realm;
    let startup = patch
        .map(|path| {
            let source =
                fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            crate::bundles::startup(profile, realm_patch, &source)
                .map_err(|e| format!("{}: {e}", path.display()))
        })
        .transpose()?;
    // Keep user linker flags and build products separate from the kernel.
    let status = Command::new("rustup")
        .args([
            "run",
            "nightly-2026-10-01",
            "cargo",
            "build",
            "-Zjson-target-spec",
            "-Zbuild-std=core,alloc",
            "-Zbuild-std-features=compiler-builtins-mem",
            "-p",
            "axon-userspace",
            "--features",
            "freestanding",
            "--target",
            "targets/aarch64-unknown-axon.json",
            "--release",
        ])
        .env("RUSTFLAGS", "-C link-arg=-Tuser/user.ld -C strip=symbols")
        .status()?;
    if !status.success() {
        return Err("userspace build failed".into());
    }
    let bin = Path::new("target")
        .join("aarch64-unknown-axon")
        .join("release");
    let init = fs::read(bin.join("init"))?;
    let fuzz = fs::read(bin.join("fuzz"))?;
    let runner = fs::read(bin.join("utest-runner"))?;
    let mmap_client = fs::read(bin.join("mmap-client"))?;
    let packages = composition.package_files(&bin)?;
    let kvd = fs::read(bin.join("demo-kvd"))?;
    let rng = fs::read(bin.join("virtio-rng"))?;
    let rng_next = fs::read(bin.join("virtio-rng-next"))?;
    let blk = fs::read(bin.join("virtio-blk"))?;
    let console = fs::read(bin.join("virtio-console"))?;
    let net = fs::read(bin.join("virtio-net"))?;
    for (name, bytes) in [
        ("init", &init),
        ("utest-runner", &runner),
        ("mmap-client", &mmap_client),
        ("fuzz", &fuzz),
        ("demo-kvd", &kvd),
        ("virtio-rng", &rng),
        ("virtio-rng.next", &rng_next),
        ("virtio-blk", &blk),
        ("virtio-console", &console),
        ("virtio-net", &net),
    ] {
        axon_boot::elf::Elf::parse(bytes, 183, 0x6000_0000)
            .map_err(|e| format!("invalid {name}: {e:?}"))?;
    }
    if profile != super::qemu::Profile::Boot {
        prepare_root(matches!(mode, ImageMode::Recovery))?;
    }
    let profile_manifest = profile.manifest();
    let mut entries: Vec<(&str, &[u8])> = vec![
        ("init", &init),
        ("utest-runner", &runner),
        ("mmap-client", &mmap_client),
        ("fuzz", &fuzz),
        ("demo-kvd", &kvd),
        ("virtio-rng", &rng),
        ("virtio-rng.next", &rng_next),
        ("virtio-blk", &blk),
        ("virtio-console", &console),
        ("virtio-net", &net),
        ("profile", &profile_manifest),
        ("drivers.bin", &composition.drivers),
        ("realm.patch", realm_patch),
    ];
    let bad_ack;
    if test_driver {
        bad_ack = fs::read(bin.join("driver-bad-ack"))?;
        entries.push(("virtio-blk.next", &bad_ack));
    }
    entries.extend(
        packages
            .iter()
            .map(|(name, data)| (name.as_str(), data.as_slice())),
    );
    if let Some(bytes) = startup.as_deref() {
        entries.push(("startup.patch", bytes));
    }
    let archive_bytes = crate::bootfs::pack(&mut entries)?;
    let cache = Path::new("target/limine");
    fs::create_dir_all(cache)?;
    let archive = cache.join(format!("limine-{VERSION}.tar.gz"));
    if !archive.exists() {
        let temporary = archive.with_extension("download");
        let url = format!(
            "https://github.com/Limine-Bootloader/Limine/releases/download/v{VERSION}/limine-binary.tar.gz"
        );
        let status = Command::new("curl")
            .args([
                "--fail",
                "--location",
                "--retry",
                "3",
                "--connect-timeout",
                "15",
                "--max-time",
                "180",
                "--output",
            ])
            .arg(&temporary)
            .arg(url)
            .status()?;
        if !status.success() {
            return Err("Limine download failed".into());
        }
        verify(&fs::read(&temporary)?)?;
        fs::rename(temporary, &archive)?;
    }
    // Verify cached downloads too, before executing or extracting their contents.
    verify(&fs::read(&archive)?)?;
    if !Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(cache)
        .arg("limine-binary/BOOTAA64.EFI")
        .status()?
        .success()
    {
        return Err("Limine extraction failed".into());
    }
    let esp = Path::new("target/esp");
    fs::create_dir_all(esp.join("EFI/BOOT"))?;
    fs::create_dir_all(esp.join("boot/limine"))?;
    fs::copy(
        cache.join("limine-binary/BOOTAA64.EFI"),
        esp.join("EFI/BOOT/BOOTAA64.EFI"),
    )?;
    fs::write(esp.join("boot/bootfs"), archive_bytes)?;
    let profile = if release { "release" } else { "debug" };
    fs::copy(
        format!("target/{}/{profile}/axon-kernel", super::TARGET),
        esp.join("boot/axon-kernel"),
    )?;
    fs::write(
        esp.join("boot/limine/limine.conf"),
        format!(
            "timeout: 0\n/Axon\n    protocol: limine\n    kaslr: no\n    path: boot():/boot/axon-kernel\n    module_path: boot():/boot/bootfs\n    cmdline: {cmdline}\n"
        ),
    )?;
    Ok(())
}

pub fn prepare_fat_root() -> Result<(), Box<dyn std::error::Error>> {
    let staging = format!("target/axon-fat-{}.tmp", std::process::id());
    fs::File::create_new(&staging)?.set_len(32 << 20)?;
    let build = || -> Result<(), Box<dyn std::error::Error>> {
        for (tool, args) in [
            ("mkfs.fat", vec!["-F", "16", "-s", "4", &staging]),
            ("mmd", vec!["-i", &staging, "::/ETC", "::/TMP"]),
            (
                "mcopy",
                vec!["-i", &staging, "target/axon-root/etc/motd", "::/ETC/MOTD"],
            ),
            (
                "mcopy",
                vec!["-i", &staging, "target/axon-root/pages.txt", "::/PAGES.TXT"],
            ),
            ("fsck.fat", vec!["-n", &staging]),
        ] {
            let mut command = if cfg!(windows) {
                let mut wsl = Command::new("wsl.exe");
                let bin = if tool.ends_with(".fat") {
                    "sbin"
                } else {
                    "bin"
                };
                wsl.arg("--exec").arg(format!("/usr/{bin}/{tool}"));
                wsl
            } else {
                Command::new(tool)
            };
            if !command.args(args).status()?.success() {
                return Err(format!("{tool} failed preparing the FAT16 test volume").into());
            }
        }
        fs::rename(&staging, "target/axon-root.fat16")?;
        Ok(())
    };
    let result = build();
    if result.is_err() {
        fs::remove_file(staging)?;
    }
    result
}

fn prepare_root(recovery_fixture: bool) -> Result<(), Box<dyn std::error::Error>> {
    let source = if recovery_fixture {
        "target/axon-recovery-root"
    } else {
        "target/axon-root"
    };
    let root = Path::new(source);
    fs::create_dir_all(root.join("etc"))?;
    fs::create_dir_all(root.join("tmp"))?;
    use axon_realmd::patch::{Action::*, encode_patch};
    for (name, id, ops) in [
        ("counter.ap1", 1, &[SetFsCounter(true)][..]),
        ("net.ap1", 2, &[ReplaceNet, SetFsCounter(false)][..]),
    ] {
        fs::write(
            root.join("etc").join(name),
            encode_patch(id, ops).map_err(|_| "invalid sample patch")?,
        )?;
    }
    let greeting = b"Welcome to Axon\n";
    fs::write(root.join("etc/motd"), greeting)?;
    // Four distinct pages and a short final page across the pager window.
    let mut pages = Vec::new();
    for byte in b'A'..=b'D' {
        pages.extend(std::iter::repeat_n(byte, 4096));
    }
    pages.extend_from_slice(b"tail\n");
    fs::write(root.join("pages.txt"), pages)?;
    if recovery_fixture {
        let recovery = root.join("recovery-dir");
        fs::create_dir_all(&recovery)?;
        for index in 0..20 {
            fs::write(recovery.join(format!("entry-{index:02}")), [index as u8])?;
        }
    }
    fs::write(
        root.join("SHA256SUMS"),
        format!("{:x}  etc/motd\n", Sha256::digest(greeting)),
    )?;
    let mut mkfs = if let Some(tool) = std::env::var_os("AXON_MKE2FS") {
        Command::new(tool)
    } else if cfg!(windows) {
        let mut cmd = Command::new("wsl.exe");
        cmd.args(["--exec", "/usr/sbin/mke2fs"]);
        cmd
    } else if Path::new("/opt/homebrew/opt/e2fsprogs/sbin/mke2fs").is_file() {
        Command::new("/opt/homebrew/opt/e2fsprogs/sbin/mke2fs")
    } else {
        Command::new("mke2fs")
    };
    // Only format a newly created staging file, never a supplied disk path.
    let staging = format!("target/axon-root-{}.tmp", std::process::id());
    fs::File::create_new(&staging)?.set_len(32 << 20)?;
    let status = mkfs
        .args([
            "-q", "-F", "-t", "ext4", "-b", "4096", "-d", source, &staging,
        ])
        .status();
    if !status.as_ref().is_ok_and(|s| s.success()) {
        fs::remove_file(&staging)?;
        return Err(
            format!("mke2fs failed ({status:?}); install e2fsprogs or set AXON_MKE2FS").into(),
        );
    }
    fs::rename(staging, "target/axon-root.ext4")?;
    Ok(())
}

fn verify(bytes: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual != SHA256 {
        return Err(format!("Limine checksum mismatch: expected {SHA256}, got {actual}; remove target/limine/limine-{VERSION}.tar.gz and retry").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn manifests_selected_profile() {
        use axon_realmd::Profile;
        for (profile, expected) in [
            (Profile::Boot, "profile=boot\nbundles=base\n"),
            (Profile::Minimal, "profile=minimal\nbundles=base,storage\n"),
            (
                Profile::Server,
                "profile=server\nbundles=base,storage,net\n",
            ),
        ] {
            let bytes = crate::bootfs::pack(&mut [("profile", &profile.manifest())]).unwrap();
            let fs = axon_boot::BootFs::parse(&bytes).unwrap();
            let manifest = fs.get("profile").unwrap();
            assert_eq!(manifest, expected.as_bytes());
            assert_eq!(Profile::from_manifest(manifest), Some(profile));
        }
        for invalid in [
            "profile=boot\nbundles=base\n\n",
            "profile=boot\nbundles=base\nextra=net\n",
            "profile=server\nbundles=base\n",
            "profile=unknown\nbundles=base\n",
        ] {
            assert_eq!(Profile::from_manifest(invalid.as_bytes()), None);
        }
    }

    #[test]
    fn rejects_corrupted_bootloader() {
        assert!(super::verify(b"corrupt download").is_err());
    }
}
