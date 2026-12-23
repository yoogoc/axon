use axon_vfsd::fixed_fat::*;
use std::collections::BTreeMap;

#[derive(Default, Clone)]
struct Disk(BTreeMap<u64, Sector>);
impl Media for Disk {
    type Error = ();
    fn sectors(&self) -> u64 {
        SECTORS
    }
    fn read(&mut self, n: u64, out: &mut Sector) -> Result<(), ()> {
        *out = self.0.get(&n).copied().unwrap_or([0; 512]);
        Ok(())
    }
    fn write(&mut self, n: u64, bytes: &Sector) -> Result<(), ()> {
        assert!(n < SECTORS);
        self.0.insert(n, *bytes);
        Ok(())
    }
    fn sync(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

#[test]
fn files_are_disjoint_and_only_the_expected_chains_can_mount() {
    let mut files = Files::create(Disk::default()).unwrap();
    assert!(files.file(2).is_err());
    files
        .file(0)
        .unwrap()
        .write(FILE_SECTORS - 1, &[1; 512])
        .unwrap();
    assert_eq!(
        files.file(0).unwrap().write(FILE_SECTORS, &[9; 512]),
        Err(Error::Invalid)
    );
    files.file(1).unwrap().write(0, &[2; 512]).unwrap();
    let disk = files.into_device();
    for sector in [0, 1, 130, 259, 260] {
        let mut invalid = disk.clone();
        invalid.0.get_mut(&sector).unwrap()[26] ^= 1;
        assert!(matches!(Files::open(invalid), Err(Error::Invalid)));
    }
    let mut files = Files::open(disk).unwrap();
    let mut out = [0; 512];
    files
        .file(0)
        .unwrap()
        .read(FILE_SECTORS - 1, &mut out)
        .unwrap();
    assert_eq!(out, [1; 512]);
    files.file(1).unwrap().read(0, &mut out).unwrap();
    assert_eq!(out, [2; 512]);
    assert!(files.file(1).unwrap().read(u64::MAX, &mut out).is_err());
    let mut dirty = Disk::default();
    dirty.0.insert(SECTORS - 1, [3; 512]);
    assert!(matches!(Files::create(dirty), Err(Error::Invalid)));
}
