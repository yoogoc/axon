use axon_boot::{BootFs, HEADER, MAGIC, MAX_FILES, PAGE, RECORD, VERSION};
use sha2::{Digest, Sha256};

pub fn pack(files: &mut [(&str, &[u8])]) -> Result<Vec<u8>, String> {
    if files.len() > MAX_FILES {
        return Err("bootfs directory too large".into());
    }
    files.sort_unstable_by_key(|f| f.0);
    let mut bytes = vec![0; HEADER + files.len() * RECORD];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&VERSION.to_le_bytes());
    bytes[12..16].copy_from_slice(&(files.len() as u32).to_le_bytes());
    bytes[16..24].copy_from_slice(&(HEADER as u64).to_le_bytes());
    for (i, (name, _)) in files.iter().enumerate() {
        let r = HEADER + i * RECORD;
        let start = u32::try_from(bytes.len()).map_err(|_| "bootfs names overflow")?;
        bytes[r..r + 4].copy_from_slice(&start.to_le_bytes());
        bytes[r + 4..r + 8].copy_from_slice(
            &u32::try_from(name.len())
                .map_err(|_| "name too long")?
                .to_le_bytes(),
        );
        bytes.extend_from_slice(name.as_bytes());
    }
    bytes.resize(bytes.len().next_multiple_of(PAGE), 0);
    for (i, (_, data)) in files.iter().enumerate() {
        let r = HEADER + i * RECORD;
        let start = bytes.len() as u64;
        bytes[r + 8..r + 16].copy_from_slice(&start.to_le_bytes());
        bytes[r + 16..r + 24].copy_from_slice(&(data.len() as u64).to_le_bytes());
        bytes[r + 24..r + 56].copy_from_slice(&Sha256::digest(data));
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len().next_multiple_of(PAGE), 0);
    }
    BootFs::parse(&bytes).map_err(|e| format!("invalid bootfs: {e:?}"))?;
    Ok(bytes)
}
#[test]
fn canonical_and_corrupt_images() {
    let mut files = [("utest-runner", &b"abc"[..]), ("init", &b"xyz"[..])];
    let mut bytes = pack(&mut files).unwrap();
    assert_eq!(bytes, pack(&mut files).unwrap());
    assert_eq!(
        BootFs::parse(&bytes).unwrap().get("init"),
        Some(&b"xyz"[..])
    );
    assert!(pack(&mut [("init", b"a"), ("init", b"b")]).is_err());
    assert!(pack(&mut [("../init", b"a")]).is_err());
    for n in [0, 7, 23, 24, 55, bytes.len() - 1] {
        assert!(BootFs::parse(&bytes[..n]).is_err());
    }
    bytes[PAGE] ^= 1;
    assert!(matches!(
        BootFs::parse(&bytes),
        Err(axon_boot::Error::Digest)
    ));
    bytes[HEADER + 8..HEADER + 16].fill(255);
    assert!(BootFs::parse(&bytes).is_err());
}
