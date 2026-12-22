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
    Duplicate,
    NotFound,
    Full,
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
    pub fn encode(self) -> Result<[u8; PATCH_LEN], Error> {
        let mut ops = [Action::ReplaceNet; 2];
        let mut n = usize::from(self.replace_net);
        if let Some(on) = self.fs_counter {
            ops[n] = Action::SetFsCounter(on);
            n += 1;
        }
        encode_patch(self.id, &ops[..n])
    }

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

/// Journal kinds follow axon.journal.EventKind ordinal order. A revert stores
/// the entire removed patch so replay also verifies its original contents.
pub const APPLY: u16 = 0;
pub const REVERT: u16 = 1;

#[derive(Default, Debug, PartialEq, Eq)]
pub struct PatchLayers {
    active: alloc::vec::Vec<PatchFile>,
    high_water: u64,
}

#[derive(Default, Debug, PartialEq, Eq, Copy, Clone)]
pub struct Effective {
    pub net: Option<u64>,
    pub fs_counter: bool,
}

/// Exclusive borrow prevents committing a stale plan. Abort by dropping the
/// transaction. No allocation is needed after journal publication.
pub struct Change<'a> {
    layers: &'a mut PatchLayers,
    patch: PatchFile,
    remove: Option<usize>,
    next: Effective,
}
impl PatchLayers {
    /// Automatically assigned IDs never alias a reverted entry, even after replay.
    /// Explicit AP1 files retain their original IDs and may be reapplied.
    pub fn next_id(&self) -> Result<u64, Error> {
        self.high_water.checked_add(1).ok_or(Error::Full)
    }
    pub fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.active.iter().map(|p| p.id)
    }
    pub fn effective(&self) -> Effective {
        Self::resolve(self.active.iter())
    }
    fn resolve<'a>(layers: impl Iterator<Item = &'a PatchFile>) -> Effective {
        let mut view = Effective::default();
        for layer in layers {
            if layer.replace_net {
                view.net = Some(layer.id);
            }
            if let Some(on) = layer.fs_counter {
                view.fs_counter = on;
            }
        }
        view
    }
    pub fn apply(&mut self, data: &[u8]) -> Result<Change<'_>, Error> {
        let patch = PatchFile::decode(data)?;
        if self.ids().any(|id| id == patch.id) {
            return Err(Error::Duplicate);
        }
        self.active.try_reserve(1).map_err(|_| Error::Full)?;
        let next = Self::resolve(self.active.iter().chain([&patch]));
        Ok(Change {
            layers: self,
            patch,
            remove: None,
            next,
        })
    }
    pub fn revert(&mut self, id: u64) -> Result<Change<'_>, Error> {
        let i = self.ids().position(|n| n == id).ok_or(Error::NotFound)?;
        let next = Self::resolve(self.active[..i].iter().chain(&self.active[i + 1..]));
        Ok(Change {
            patch: self.active[i],
            layers: self,
            remove: Some(i),
            next,
        })
    }
    pub fn replay(&mut self, kind: u16, data: &[u8]) -> Result<(), Error> {
        match kind {
            APPLY => self.apply(data)?.commit(),
            REVERT => {
                let patch = PatchFile::decode(data)?;
                let change = self.revert(patch.id)?;
                if change.patch != patch {
                    return Err(Error::InvalidData);
                }
                change.commit();
            }
            _ => return Err(Error::InvalidOps),
        }
        Ok(())
    }
}
impl Change<'_> {
    pub fn next(&self) -> Effective {
        self.next
    }
    pub fn record(&self) -> (u16, [u8; PATCH_LEN]) {
        let bytes = self.patch.encode().expect("validated patch");
        (if self.remove.is_some() { REVERT } else { APPLY }, bytes)
    }
    pub fn commit(self) {
        if let Some(i) = self.remove {
            self.layers.active.remove(i);
        } else {
            self.layers.high_water = self.layers.high_water.max(self.patch.id);
            self.layers.active.push(self.patch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Action::*;
    use super::*;

    #[test]
    fn shadowed_reverts_abort_and_replay() {
        let a = encode_patch(1, &[SetFsCounter(true), ReplaceNet]).unwrap();
        let b = encode_patch(2, &[SetFsCounter(false)]).unwrap();
        let c = encode_patch(3, &[SetFsCounter(true)]).unwrap();
        let mut live = PatchLayers::default();
        let mut replay = PatchLayers::default();
        assert_eq!(live.apply(&a).unwrap().next().net, Some(1));
        assert_eq!(live.effective(), Effective::default());
        for (kind, bytes) in [
            (APPLY, a),
            (APPLY, b),
            (APPLY, c),
            (REVERT, b),
            (REVERT, c),
            (REVERT, a),
        ] {
            let patch = PatchFile::decode(&bytes).unwrap();
            let change = if kind == APPLY {
                live.apply(&bytes)
            } else {
                live.revert(patch.id)
            }
            .unwrap();
            assert_eq!(change.record(), (kind, bytes));
            let expected = change.next();
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(expected, live.effective());
            assert_eq!(live, replay);
            if kind == REVERT && bytes != a {
                assert!(live.effective().fs_counter);
            }
            if kind == APPLY {
                assert!(matches!(live.apply(&bytes), Err(Error::Duplicate)));
            }
        }
        assert_eq!(live.effective(), Effective::default());
        assert_eq!(live.replay(REVERT, &a), Err(Error::NotFound));
        live.replay(APPLY, &a).unwrap();
        let wrong = encode_patch(1, &[ReplaceNet]).unwrap();
        assert_eq!(live.replay(REVERT, &wrong), Err(Error::InvalidData));
        assert!(live.effective().fs_counter);
    }

    #[test]
    fn generated_ids_track_only_committed_applies_across_replay_and_exhaustion() {
        let mut layers = PatchLayers::default();
        let a = encode_patch(19, &[ReplaceNet]).unwrap();
        let b = encode_patch(2, &[SetFsCounter(false)]).unwrap();
        let last = encode_patch(u64::MAX, &[ReplaceNet]).unwrap();
        assert!(layers.apply(&a).is_ok());
        assert_eq!(layers.next_id(), Ok(1));
        layers.replay(APPLY, &a).unwrap();
        layers.replay(APPLY, &b).unwrap();
        layers.replay(REVERT, &a).unwrap();
        assert_eq!(layers.next_id(), Ok(20));
        layers.replay(APPLY, &last).unwrap();
        layers.replay(REVERT, &last).unwrap();
        assert_eq!(layers.next_id(), Err(Error::Full));
    }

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
