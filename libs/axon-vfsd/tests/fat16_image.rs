use axon_vfsd::{
    BlockDevice, BlockDeviceWrite, BlockError, Fat16, Fat16Error, Namespace, SECTOR_SIZE,
};
use std::{fs, io::Write, process::Command};

struct Image(Vec<u8>);

impl BlockDevice for Image {
    fn sector_count(&self) -> u64 {
        (self.0.len() / SECTOR_SIZE) as u64
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.0.as_slice().read_sectors(sector, out)
    }
}

impl BlockDeviceWrite for &mut Image {
    fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), BlockError> {
        assert!(data.len().is_multiple_of(SECTOR_SIZE));
        let start = sector as usize * SECTOR_SIZE;
        self.0[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn sync(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

fn run(tool: &str, args: &[&str]) -> bool {
    let mut command = if cfg!(windows) {
        let mut wsl = Command::new("wsl.exe");
        wsl.args(["-e", &format!("/usr/sbin/{tool}")]);
        wsl
    } else {
        Command::new(tool)
    };
    command.args(args).status().unwrap().success()
}

#[test]
#[ignore = "requires dosfstools on Linux or WSL"]
fn esp_directory_roundtrip() {
    let path = format!("fat16-{}.img", std::process::id());
    assert!(run("mkfs.fat", &["-C", "-F", "16", &path, "32768"]));
    let mut image = Image(fs::read(&path).unwrap());
    fs::remove_file(&path).unwrap();
    let mut volume = Fat16::mount(&mut image).unwrap();
    volume.create_directory_path("EFI").unwrap();
    volume.create_directory_path("STAGING").unwrap();
    volume.create_directory_path("STAGING/BOOT").unwrap();
    volume.rename_path("STAGING/BOOT", "EFI/BOOT").unwrap();
    volume.delete_root_directory("STAGING").unwrap();
    assert!(volume.rename_path("EFI/BOOT/..", "EFI/BOOT/OTHER").is_err());
    assert!(volume.delete_directory_path("EFI/BOOT/.").is_err());
    volume.create_directory_path("EFI/TEMP").unwrap();
    volume.delete_directory_path("EFI/TEMP").unwrap();
    volume
        .create_file_path("EFI/BOOT/AXON.CFG", b"mode=boot")
        .unwrap();
    volume
        .write_file_path("EFI/BOOT/AXON.CFG", 5, b"safe")
        .unwrap();
    assert_eq!(
        volume.delete_directory_path("EFI/BOOT"),
        Err(Fat16Error::Invalid)
    );
    fs::File::create_new(&path)
        .unwrap()
        .write_all(&image.0)
        .unwrap();
    let check = run("fsck.fat", &["-n", &path]);
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(check);
    let mut reopened = Fat16::mount(bytes.as_slice()).unwrap();
    let resolved = Namespace::with_root("fat", true)
        .resolve_path("/EFI/BOOT/AXON.CFG", &mut [("fat", &mut reopened)])
        .unwrap();
    assert_eq!(
        reopened
            .read_file_path(std::str::from_utf8(&resolved.local_path).unwrap())
            .unwrap(),
        b"mode=safe"
    );
}
