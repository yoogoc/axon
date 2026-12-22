//! T2.4 boot patches for the guest's net provider and fs interceptor only.
//! This small binary format is not the general AXI patch schema.

/// AP1: magic (3), target flags (1), nonzero id (8), CRC-32 (4), little endian.
pub const PATCH_LEN: usize = 16;
const NET: u8 = 1;
const FS_OFF: u8 = 2;
const FS_ON: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Rebind net and establish a fresh listener, including on revert.
    ReplaceNet,
    /// Attach (true) or detach (false) fs counter interception.
    SetFsCounter(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidData,
    InvalidId,
    InvalidOps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PatchFile {
    pub id: u64,
    pub replace_net: bool,
    pub fs_counter: Option<bool>,
}

/// Encode one or both targets, at most once each. Input order is immaterial.
pub fn encode_patch(id: u64, ops: &[Action]) -> Result<[u8; PATCH_LEN], Error> {
    let mut flags = 0;
    for op in ops {
        flags |= match op {
            Action::ReplaceNet if flags & NET == 0 => NET,
            Action::SetFsCounter(on) if flags & (FS_ON | FS_OFF) == 0 => {
                if *on {
                    FS_ON
                } else {
                    FS_OFF
                }
            }
            _ => return Err(Error::InvalidOps),
        };
    }
    PatchFile::from_flags(id, flags)?;
    let mut bytes = [0; PATCH_LEN];
    bytes[..3].copy_from_slice(b"AP1");
    bytes[3] = flags;
    bytes[4..12].copy_from_slice(&id.to_le_bytes());
    let crc = crc32(&bytes[..12]);
    bytes[12..].copy_from_slice(&crc.to_le_bytes());
    Ok(bytes)
}

impl PatchFile {
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let (id, flags) = decode_header(bytes, b"AP1", PATCH_LEN)?;
        Self::from_flags(id, flags)
    }

    fn from_flags(id: u64, flags: u8) -> Result<Self, Error> {
        if id == 0 {
            return Err(Error::InvalidId);
        }
        if flags == 0 || flags & !(NET | FS_OFF | FS_ON) != 0 {
            return Err(Error::InvalidOps);
        }
        let fs_counter = match flags & (FS_OFF | FS_ON) {
            0 => None,
            FS_ON => Some(true),
            FS_OFF => Some(false),
            _ => return Err(Error::InvalidOps),
        };
        Ok(Self {
            id,
            replace_net: flags & NET != 0,
            fs_counter,
        })
    }
}

fn decode_header(bytes: &[u8], magic: &[u8; 3], len: usize) -> Result<(u64, u8), Error> {
    if bytes.len() != len
        || !bytes.starts_with(magic)
        || crc32(&bytes[..len - 4]).to_le_bytes() != bytes[len - 4..]
    {
        return Err(Error::InvalidData);
    }
    let id = u64::from_le_bytes(bytes[4..12].try_into().map_err(|_| Error::InvalidData)?);
    Ok((id, bytes[3]))
}

// IEEE CRC-32 for accidental corruption, not authentication.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xedb8_8320 } else { 0 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::Action::*;
    use super::*;

    #[test]
    fn canonical_checked_patch_files() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let bytes = encode_patch(u64::MAX, &[SetFsCounter(false), ReplaceNet]).unwrap();
        assert_eq!(
            bytes,
            encode_patch(u64::MAX, &[ReplaceNet, SetFsCounter(false)]).unwrap()
        );
        assert_eq!(
            PatchFile::decode(&bytes),
            Ok(PatchFile {
                id: u64::MAX,
                replace_net: true,
                fs_counter: Some(false),
            })
        );
        assert_eq!(encode_patch(0, &[ReplaceNet]), Err(Error::InvalidId));
        assert_eq!(encode_patch(1, &[]), Err(Error::InvalidOps));
        assert_eq!(encode_patch(1, &[ReplaceNet; 2]), Err(Error::InvalidOps));
        assert_eq!(
            encode_patch(1, &[SetFsCounter(true), SetFsCounter(false)]),
            Err(Error::InvalidOps)
        );
    }

    #[test]
    fn reject_bad_framing_and_unsupported_flags() {
        let mut bytes = encode_patch(1, &[ReplaceNet]).unwrap();
        for len in 0..PATCH_LEN {
            assert!(PatchFile::decode(&bytes[..len]).is_err());
        }
        assert!(PatchFile::decode(&[bytes, bytes].concat()).is_err());
        bytes[4] ^= 2;
        assert_eq!(PatchFile::decode(&bytes), Err(Error::InvalidData));
        for flags in [0, FS_OFF | FS_ON, NET | 8] {
            bytes[3] = flags;
            let crc = crc32(&bytes[..12]);
            bytes[12..].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(PatchFile::decode(&bytes), Err(Error::InvalidOps));
        }
    }
}
