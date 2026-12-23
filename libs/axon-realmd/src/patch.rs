//! Durable root layers: AP1 built-ins, AP2 configuration, AP3 membership, AP4 batches, AP5 interception.
use alloc::{string::String, vec::Vec};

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessEdit {
    Intercept(String, String, bool),
    Replace(String, String, Option<Vec<u8>>),
    Config(String, Option<Vec<u8>>),
    Membership(String, bool),
}

impl ProcessEdit {
    pub fn name(&self) -> &str {
        match self {
            Self::Config(name, _)
            | Self::Membership(name, _)
            | Self::Replace(name, ..)
            | Self::Intercept(name, ..) => name,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Layer {
    Builtin(PatchFile),
    Intercept {
        id: u64,
        name: String,
        key: String,
        enabled: bool,
    },
    Batch {
        id: u64,
        edits: Vec<ProcessEdit>,
    },
    Membership {
        id: u64,
        name: String,
        present: bool,
    },
    Process {
        id: u64,
        name: String,
        config: Vec<u8>,
    },
}

impl Layer {
    fn id(&self) -> u64 {
        match self {
            Self::Builtin(file) => file.id,
            Self::Intercept { id, .. } => *id,
            Self::Process { id, .. } | Self::Membership { id, .. } | Self::Batch { id, .. } => *id,
        }
    }

    fn validate_package(id: u64, name: &str) -> Result<(), Error> {
        if id == 0 {
            return Err(Error::InvalidId);
        }
        if matches!(name, "" | "." | "..")
            || name.len() > u8::MAX as usize
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(Error::InvalidData);
        }
        Ok(())
    }

    fn membership(id: u64, name: &str, present: bool) -> Result<Self, Error> {
        Self::validate_package(id, name)?;
        Ok(Self::Membership {
            id,
            name: name.into(),
            present,
        })
    }

    fn process(id: u64, name: &str, config: &[u8]) -> Result<Self, Error> {
        Self::validate_package(id, name)?;
        if !config.len().is_multiple_of(8)
            || config.len() > axon_journald::volume::MAX_PAYLOAD - PATCH_LEN - name.len()
        {
            return Err(Error::InvalidData);
        }
        Ok(Self::Process {
            id,
            name: name.into(),
            config: config.into(),
        })
    }

    fn batch(id: u64, edits: Vec<ProcessEdit>) -> Result<Self, Error> {
        if !(2..=u8::MAX as usize).contains(&edits.len())
            && !matches!(edits.as_slice(), [ProcessEdit::Replace(..)])
        {
            return Err(Error::InvalidOps);
        }
        let mut size = PATCH_LEN;
        for (index, edit) in edits.iter().enumerate() {
            Self::validate_package(id, edit.name())?;
            if edits[..index].iter().any(|old| match (old, edit) {
                (
                    ProcessEdit::Intercept(left, first, _),
                    ProcessEdit::Intercept(right, second, _),
                ) => left == right && first == second,
                _ => old.name() == edit.name(),
            }) {
                return Err(Error::Duplicate);
            }
            size += 4 + edit.name().len();
            match edit {
                ProcessEdit::Intercept(_, key, _) => {
                    Self::validate_package(id, key)?;
                    size += key.len();
                }
                ProcessEdit::Replace(_, package, Some(bytes)) if bytes.len().is_multiple_of(8) => {
                    Self::validate_package(id, package)?;
                    size += 1 + package.len() + bytes.len();
                }
                ProcessEdit::Config(_, Some(bytes)) if bytes.len().is_multiple_of(8) => {
                    size += bytes.len()
                }
                ProcessEdit::Membership(..) => (),
                _ => return Err(Error::InvalidOps),
            }
            if size > axon_journald::volume::MAX_PAYLOAD {
                return Err(Error::Full);
            }
        }
        Ok(Self::Batch { id, edits })
    }

    fn intercept(id: u64, name: &str, key: &str, enabled: bool) -> Result<Self, Error> {
        Self::validate_package(id, name)?;
        Self::validate_package(id, key)?;
        if PATCH_LEN + name.len() + 1 + key.len() > axon_journald::volume::MAX_PAYLOAD {
            return Err(Error::Full);
        }
        Ok(Self::Intercept {
            id,
            name: name.into(),
            key: key.into(),
            enabled,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut intercept = Vec::new();
        let (magic, name, payload) = match self {
            Self::Intercept {
                name, key, enabled, ..
            } => {
                intercept.push(u8::from(*enabled));
                intercept.extend_from_slice(key.as_bytes());
                (b"AP5", name, intercept.as_slice())
            }
            Self::Batch { id, edits } => {
                let mut bytes = b"AP4".to_vec();
                bytes.push(edits.len() as u8);
                bytes.extend_from_slice(&id.to_le_bytes());
                for edit in edits {
                    let mut replacement = Vec::new();
                    let (tag, config): (u8, &[u8]) = match edit {
                        ProcessEdit::Intercept(_, key, enabled) => {
                            (4 + u8::from(*enabled), key.as_bytes())
                        }
                        ProcessEdit::Replace(_, package, Some(config)) => {
                            replacement.push(package.len() as u8);
                            replacement.extend_from_slice(package.as_bytes());
                            replacement.extend_from_slice(config);
                            (3, &replacement)
                        }
                        ProcessEdit::Membership(_, present) => (u8::from(*present), &[]),
                        ProcessEdit::Config(_, Some(config)) => (2, config),
                        ProcessEdit::Config(_, None) | ProcessEdit::Replace(_, _, None) => {
                            unreachable!()
                        }
                    };
                    bytes.extend_from_slice(&[tag, edit.name().len() as u8]);
                    bytes.extend_from_slice(&(config.len() as u16).to_le_bytes());
                    bytes.extend_from_slice(edit.name().as_bytes());
                    bytes.extend_from_slice(config);
                }
                bytes.extend_from_slice(&crc32(&bytes).to_le_bytes());
                return bytes;
            }
            Self::Builtin(file) => return file.encode().expect("validated patch").to_vec(),
            Self::Process { name, config, .. } => (b"AP2", name, config.as_slice()),
            Self::Membership { name, present, .. } => {
                (b"AP3", name, if *present { &[1][..] } else { &[0][..] })
            }
        };
        let mut bytes = Vec::with_capacity(PATCH_LEN + name.len() + payload.len());
        bytes.extend_from_slice(magic);
        bytes.push(name.len() as u8);
        bytes.extend_from_slice(&self.id().to_le_bytes());
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(&crc32(&bytes).to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.starts_with(b"AP1") {
            return PatchFile::decode(bytes).map(Self::Builtin);
        }
        if !(PATCH_LEN..=axon_journald::volume::MAX_PAYLOAD).contains(&bytes.len()) {
            return Err(Error::InvalidData);
        }
        if bytes.starts_with(b"AP4") {
            let (id, count) = decode_header(bytes, b"AP4", bytes.len())?;
            let mut rest = &bytes[12..bytes.len() - 4];
            let mut edits = Vec::new();
            for _ in 0..count {
                let (header, body) = rest.split_at_checked(4).ok_or(Error::InvalidData)?;
                let len = u16::from_le_bytes([header[2], header[3]]) as usize;
                let (name, body) = body
                    .split_at_checked(header[1] as usize)
                    .ok_or(Error::InvalidData)?;
                let name = core::str::from_utf8(name)
                    .map_err(|_| Error::InvalidData)?
                    .into();
                let (config, tail) = body.split_at_checked(len).ok_or(Error::InvalidData)?;
                edits.push(match header[0] {
                    tag @ 0..=1 if len == 0 => ProcessEdit::Membership(name, tag == 1),
                    2 => ProcessEdit::Config(name, Some(config.to_vec())),
                    tag @ 4..=5 => ProcessEdit::Intercept(
                        name,
                        core::str::from_utf8(config)
                            .map_err(|_| Error::InvalidData)?
                            .into(),
                        tag == 5,
                    ),
                    3 => {
                        let (&size, body) = config.split_first().ok_or(Error::InvalidData)?;
                        let (package, bytes) = body
                            .split_at_checked(size as usize)
                            .ok_or(Error::InvalidData)?;
                        let package =
                            core::str::from_utf8(package).map_err(|_| Error::InvalidData)?;
                        ProcessEdit::Replace(name, package.into(), Some(bytes.to_vec()))
                    }
                    _ => return Err(Error::InvalidData),
                });
                rest = tail;
            }
            if !rest.is_empty() {
                return Err(Error::InvalidData);
            }
            return Self::batch(id, edits);
        }
        if bytes.starts_with(b"AP5") {
            let (id, len) = decode_header(bytes, b"AP5", bytes.len())?;
            let (name, body) = bytes[12..bytes.len() - 4]
                .split_at_checked(len as usize)
                .ok_or(Error::InvalidData)?;
            let [enabled @ 0..=1, key @ ..] = body else {
                return Err(Error::InvalidData);
            };
            return Self::intercept(
                id,
                core::str::from_utf8(name).map_err(|_| Error::InvalidData)?,
                core::str::from_utf8(key).map_err(|_| Error::InvalidData)?,
                *enabled == 1,
            );
        }
        let membership = bytes.starts_with(b"AP3");
        let (id, len) =
            decode_header(bytes, if membership { b"AP3" } else { b"AP2" }, bytes.len())?;
        let (name, config) = bytes[12..bytes.len() - 4]
            .split_at_checked(len as usize)
            .ok_or(Error::InvalidData)?;
        let name = core::str::from_utf8(name).map_err(|_| Error::InvalidData)?;
        if membership {
            return match config {
                [present @ 0..=1] => Self::membership(id, name, *present == 1),
                _ => Err(Error::InvalidData),
            };
        }
        Self::process(id, name, config)
    }
}

pub fn record_id(bytes: &[u8]) -> Result<u64, Error> {
    Layer::decode(bytes).map(|layer| layer.id())
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct PatchLayers {
    active: Vec<Layer>,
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
    patch: Layer,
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
        self.active.iter().map(Layer::id)
    }
    pub fn effective(&self) -> Effective {
        Self::resolve(self.active.iter())
    }
    pub fn process_config(&self, package: &str) -> Option<&[u8]> {
        self.config_except(package, None)
    }
    fn config_except(&self, package: &str, skip: Option<u64>) -> Option<&[u8]> {
        self.active
            .iter()
            .rev()
            .filter(|layer| Some(layer.id()) != skip)
            .find_map(|layer| match layer {
                Layer::Process { name, config, .. } if name == package => Some(config.as_slice()),
                Layer::Batch { edits, .. } => edits.iter().find_map(|edit| match edit {
                    ProcessEdit::Config(name, config) | ProcessEdit::Replace(name, _, config)
                        if name == package =>
                    {
                        config.as_deref()
                    }
                    _ => None,
                }),
                _ => None,
            })
    }
    pub fn process_package<'a>(&'a self, name: &'a str) -> &'a str {
        self.replacement(name, None)
            .map_or(name, |(_, package)| package)
    }
    fn replacement(&self, name: &str, skip: Option<u64>) -> Option<(u64, &str)> {
        self.active.iter().rev().find_map(|layer| match layer {
            Layer::Batch { id, edits } if Some(*id) != skip => {
                edits.iter().find_map(|edit| match edit {
                    ProcessEdit::Replace(target, package, _) if target == name => {
                        Some((*id, package.as_str()))
                    }
                    _ => None,
                })
            }
            _ => None,
        })
    }
    pub fn process_present(&self, package: &str) -> bool {
        self.present_except(package, None)
    }
    fn present_except(&self, package: &str, skip: Option<u64>) -> bool {
        self.active
            .iter()
            .rev()
            .find_map(|layer| match layer {
                Layer::Membership { id, name, present } if Some(*id) != skip && name == package => {
                    Some(*present)
                }
                Layer::Batch { id, edits } if Some(*id) != skip => {
                    edits.iter().find_map(|edit| match edit {
                        ProcessEdit::Membership(name, present) if name == package => Some(*present),
                        _ => None,
                    })
                }
                _ => None,
            })
            .unwrap_or(true)
    }
    fn resolve<'a>(layers: impl Iterator<Item = &'a Layer>) -> Effective {
        let mut view = Effective::default();
        for layer in layers {
            let Layer::Builtin(layer) = layer else {
                continue;
            };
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
        self.stage(Layer::decode(data)?)
    }
    pub fn set_process(&mut self, name: &str, config: &[u8]) -> Result<Change<'_>, Error> {
        self.stage(Layer::process(self.next_id()?, name, config)?)
    }
    pub fn set_membership(&mut self, name: &str, present: bool) -> Result<Change<'_>, Error> {
        self.stage(Layer::membership(self.next_id()?, name, present)?)
    }
    pub fn intercept(&mut self, name: &str, key: &str, enabled: bool) -> Result<Change<'_>, Error> {
        self.stage(Layer::intercept(self.next_id()?, name, key, enabled)?)
    }
    pub fn interception(&self, name: &str, key: &str) -> bool {
        self.interception_except(name, key, None)
    }
    fn interception_except(&self, name: &str, key: &str, skip: Option<u64>) -> bool {
        self.active
            .iter()
            .rev()
            .find_map(|layer| match layer {
                Layer::Intercept {
                    id,
                    name: package,
                    key: target,
                    enabled,
                } if Some(*id) != skip && package == name && target == key => Some(*enabled),
                Layer::Batch { id, edits } if Some(*id) != skip => {
                    edits.iter().find_map(|edit| match edit {
                        ProcessEdit::Intercept(package, target, enabled)
                            if package == name && target == key =>
                        {
                            Some(*enabled)
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .unwrap_or(false)
    }
    pub fn batch(&mut self, edits: Vec<ProcessEdit>) -> Result<Change<'_>, Error> {
        self.stage(Layer::batch(self.next_id()?, edits)?)
    }
    fn stage(&mut self, patch: Layer) -> Result<Change<'_>, Error> {
        if self.ids().any(|id| id == patch.id()) {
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
            patch: self.active[i].clone(),
            layers: self,
            remove: Some(i),
            next,
        })
    }
    pub fn replay(&mut self, kind: u16, data: &[u8]) -> Result<(), Error> {
        match kind {
            APPLY => self.apply(data)?.commit(),
            REVERT => {
                let patch = Layer::decode(data)?;
                let change = self.revert(patch.id())?;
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
    pub fn id(&self) -> u64 {
        self.patch.id()
    }
    pub fn interception_target(&self) -> Option<(&str, &str, bool)> {
        let Layer::Intercept {
            id,
            name,
            key,
            enabled,
        } = &self.patch
        else {
            return None;
        };
        let next = if self.remove.is_some() {
            self.layers.interception_except(name, key, Some(*id))
        } else {
            *enabled
        };
        Some((name, key, next))
    }
    pub fn batch_targets(&self) -> Option<Vec<ProcessEdit>> {
        let Layer::Batch { id, edits } = &self.patch else {
            return None;
        };
        let mut targets = edits.clone();
        if self.remove.is_some() {
            targets.retain(|edit| match edit {
                ProcessEdit::Replace(name, ..) => self
                    .layers
                    .replacement(name, None)
                    .is_some_and(|(current, _)| current == *id),
                _ => true,
            });
            for edit in &mut targets {
                match edit {
                    ProcessEdit::Intercept(name, key, enabled) => {
                        *enabled = self.layers.interception_except(name, key, Some(*id));
                    }
                    ProcessEdit::Replace(name, package, config) => {
                        *package = self
                            .layers
                            .replacement(name, Some(*id))
                            .map_or(name.as_str(), |(_, previous)| previous)
                            .into();
                        *config = self
                            .layers
                            .config_except(name, Some(*id))
                            .map(<[u8]>::to_vec);
                    }
                    ProcessEdit::Config(name, config) => {
                        *config = self
                            .layers
                            .config_except(name, Some(*id))
                            .map(<[u8]>::to_vec)
                    }
                    ProcessEdit::Membership(name, present) => {
                        *present = self.layers.present_except(name, Some(*id))
                    }
                }
            }
        }
        Some(targets)
    }
    pub fn membership_target(&self) -> Option<(&str, bool)> {
        let Layer::Membership { id, name, present } = &self.patch else {
            return None;
        };
        Some((
            name,
            if self.remove.is_some() {
                self.layers.present_except(name, Some(*id))
            } else {
                *present
            },
        ))
    }
    pub fn process_target(&self) -> Option<(&str, Option<&[u8]>)> {
        let Layer::Process { name, config, .. } = &self.patch else {
            return None;
        };
        let Some(_) = self.remove else {
            return Some((name, Some(config)));
        };
        let next = self.layers.config_except(name, Some(self.id()));
        Some((name, next))
    }
    pub fn record(&self) -> (u16, Vec<u8>) {
        let bytes = self.patch.encode();
        (if self.remove.is_some() { REVERT } else { APPLY }, bytes)
    }
    pub fn commit(self) {
        if let Some(i) = self.remove {
            self.layers.active.remove(i);
        } else {
            self.layers.high_water = self.layers.high_water.max(self.patch.id());
            self.layers.active.push(self.patch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Action::*;
    use super::*;

    #[test]
    fn one_interceptor_can_edit_distinct_targets_but_not_repeat_one() {
        use ProcessEdit::Intercept;
        let mut layers = PatchLayers::default();
        let first = Intercept("audit".into(), "hello".into(), true);
        let second = Intercept("audit".into(), "stats".into(), true);
        assert!(
            layers
                .batch(alloc::vec![first.clone(), first.clone()])
                .is_err()
        );
        let (_, bytes) = layers.batch(alloc::vec![first, second]).unwrap().record();
        layers.replay(APPLY, &bytes).unwrap();
        layers.intercept("audit", "hello", false).unwrap().commit();
        assert!(!layers.interception("audit", "hello"));
        assert!(layers.interception("audit", "stats"));
        layers.revert(1).unwrap().commit();
        assert!(!layers.interception("audit", "stats"));
    }

    #[test]
    fn mixed_interception_resolves_across_single_and_batch_layers() {
        use ProcessEdit::*;
        let mut live = PatchLayers::default();
        let mut replay = PatchLayers::default();
        for index in 0..3 {
            let change = if index == 1 {
                live.batch(alloc::vec![
                    Intercept("probe".into(), "hello".into(), false),
                    Config("service".into(), Some(alloc::vec![1;8]))
                ])
            } else {
                live.intercept("probe", "hello", true)
            }
            .unwrap();
            let (kind, bytes) = change.record();
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(live, replay);
            assert_eq!(live.interception("probe", "hello"), index != 1);
        }
        assert_eq!(
            live.revert(3).unwrap().interception_target(),
            Some(("probe", "hello", false))
        );
        let revert = live.revert(2).unwrap();
        assert_eq!(
            revert.batch_targets(),
            Some(alloc::vec![
                Intercept("probe".into(), "hello".into(), true),
                Config("service".into(), None)
            ])
        );
        let (kind, bytes) = revert.record();
        revert.commit();
        replay.replay(kind, &bytes).unwrap();
        assert_eq!(live, replay);
        assert!(live.interception("probe", "hello"));
        assert_eq!(live.process_config("service"), None);
    }

    #[test]
    fn interceptor_layers_bind_package_and_key_and_replay_exact_reverts() {
        let mut layers = PatchLayers::default();
        let mut replay = PatchLayers::default();
        for enabled in [true, false] {
            let change = layers
                .intercept("probe", "telemetry.stats", enabled)
                .unwrap();
            let (kind, bytes) = change.record();
            assert_eq!(record_id(&bytes), Ok(change.id()));
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(layers, replay);
            assert_eq!(layers.interception("probe", "telemetry.stats"), enabled);
            assert!(!layers.interception("other", "telemetry.stats"));
            assert!(!layers.interception("probe", "telemetry"));
        }
        assert_eq!(
            layers.revert(1).unwrap().interception_target(),
            Some(("probe", "telemetry.stats", false))
        );
        let wrong = Layer::intercept(2, "probe", "other", false)
            .unwrap()
            .encode();
        assert_eq!(replay.replay(REVERT, &wrong), Err(Error::InvalidData));
        for id in [2, 1] {
            let change = layers.revert(id).unwrap();
            assert_eq!(
                change.interception_target(),
                Some(("probe", "telemetry.stats", id == 2))
            );
            let (kind, bytes) = change.record();
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(layers, replay);
        }
        assert!(layers.intercept("probe", "", true).is_err());
        assert!(layers.intercept("../probe", "hello", true).is_err());
        assert_eq!(layers.next_id(), Ok(3));
    }

    #[test]
    fn replacement_replay_and_revert_preserve_independent_overrides() {
        use ProcessEdit::*;
        let mut layers = PatchLayers::default();
        let mut replay = PatchLayers::default();
        for target in ["second", "third"] {
            let change = layers
                .batch(alloc::vec![Replace(
                    "worker".into(),
                    target.into(),
                    Some(Vec::new())
                )])
                .unwrap();
            let (kind, bytes) = change.record();
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(replay, layers);
            assert_eq!(replay.process_package("worker"), target);
        }
        layers.set_process("worker", &[1; 8]).unwrap().commit();
        assert_eq!(layers.revert(1).unwrap().batch_targets(), Some(Vec::new()));
        let revert = layers.revert(2).unwrap();
        assert_eq!(
            revert.batch_targets(),
            Some(alloc::vec![Replace(
                "worker".into(),
                "second".into(),
                Some(alloc::vec![1;8])
            )])
        );
        revert.commit();
        assert_eq!(layers.process_package("worker"), "second");
        assert_eq!(layers.process_config("worker"), Some(&[1; 8][..]));
        assert!(
            layers
                .batch(alloc::vec![Replace(
                    "worker".into(),
                    "../bad".into(),
                    Some(Vec::new())
                )])
                .is_err()
        );
    }

    #[test]
    fn batch_replays_as_one_layer_and_resolves_overlapping_reverts() {
        use ProcessEdit::*;
        let mut layers = PatchLayers::default();
        let mut replay = PatchLayers::default();
        let edits = alloc::vec![
            Config("hello".into(), Some(alloc::vec![1;8])),
            Membership("probe".into(), false)
        ];
        let change = layers.batch(edits.clone()).unwrap();
        assert_eq!(change.batch_targets(), Some(edits));
        let (kind, record) = change.record();
        assert_eq!(record_id(&record), Ok(1));
        change.commit();
        replay.replay(kind, &record).unwrap();
        assert_eq!(replay, layers);
        assert!(!layers.process_present("probe"));
        assert_eq!(layers.process_config("hello"), Some(&[1; 8][..]));
        layers.set_process("hello", &[2; 8]).unwrap().commit();
        assert_eq!(
            layers.revert(2).unwrap().process_target(),
            Some(("hello", Some(&[1; 8][..])))
        );
        let revert = layers.revert(1).unwrap();
        assert_eq!(
            revert.batch_targets(),
            Some(alloc::vec![
                Config("hello".into(), Some(alloc::vec![2;8])),
                Membership("probe".into(), true)
            ])
        );
        revert.commit();
        replay.replay(REVERT, &record).unwrap();
        assert_eq!(replay.process_config("hello"), None);
        assert!(replay.process_present("probe"));
        assert_eq!(replay.next_id(), Ok(2));
    }

    #[test]
    fn rejects_partial_duplicate_and_oversized_batches_before_commit() {
        use ProcessEdit::*;
        let mut layers = PatchLayers::default();
        let first = Membership("worker".into(), true);
        assert!(
            layers
                .batch(alloc::vec![
                    first.clone(),
                    Config("worker".into(), Some(Vec::new()))
                ])
                .is_err()
        );
        assert!(
            layers
                .batch(alloc::vec![
                    first.clone(),
                    Config("other".into(), Some(alloc::vec![0;464]))
                ])
                .is_err()
        );
        let bytes = layers
            .batch(alloc::vec![first, Membership("other".into(), false)])
            .unwrap()
            .record()
            .1;
        for (index, value) in [(3, 1), (3, 3), (12, 9), (13, 255), (15, 1)] {
            let mut corrupt = bytes.clone();
            corrupt[index] = value;
            let end = corrupt.len() - 4;
            let checksum = crc32(&corrupt[..end]);
            corrupt[end..].copy_from_slice(&checksum.to_le_bytes());
            assert!(layers.replay(APPLY, &corrupt).is_err());
        }
        assert_eq!(layers, PatchLayers::default());
    }

    #[test]
    fn membership_replay_is_independent_of_config_and_revert_order() {
        let mut live = PatchLayers::default();
        let mut replay = PatchLayers::default();
        for step in 0..5 {
            let change = match step {
                0 => live.set_membership("worker", false),
                1 => live.set_process("worker", &[]),
                2 => live.set_membership("worker", true),
                3 => live.revert(1),
                _ => live.revert(3),
            }
            .unwrap();
            let (kind, bytes) = change.record();
            assert_eq!(record_id(&bytes), Ok(change.id()));
            assert_eq!(
                change.membership_target(),
                (step != 1).then_some(("worker", step >= 2))
            );
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(live, replay);
            assert_eq!(live.process_present("worker"), step >= 2);
            assert!(live.process_present("other"));
            if step == 2 {
                assert_eq!(
                    live.revert(3).unwrap().membership_target(),
                    Some(("worker", false))
                );
            }
        }
        assert_eq!(live.process_config("worker"), Some(&[][..]));
        assert_eq!(live.next_id(), Ok(4));
    }

    #[test]
    fn membership_rejects_malformed_or_mismatched_records() {
        let mut layers = PatchLayers::default();
        assert!(layers.set_membership("..", false).is_err());
        let mut bytes = layers.set_membership("worker", false).unwrap().record().1;
        layers.replay(APPLY, &bytes).unwrap();
        let wrong = Layer::membership(1, "worker", true).unwrap().encode();
        assert_eq!(layers.replay(REVERT, &wrong), Err(Error::InvalidData));
        let end = bytes.len() - 4;
        bytes[end - 1] = 2;
        assert_eq!(record_id(&bytes), Err(Error::InvalidData));
        let checksum = crc32(&bytes[..end]);
        bytes[end..].copy_from_slice(&checksum.to_le_bytes());
        assert_eq!(record_id(&bytes), Err(Error::InvalidData));
        assert!(!layers.process_present("worker"));
    }

    #[test]
    fn process_layers_mix_with_ap1_and_revert_by_exact_record() {
        let mut live = PatchLayers::default();
        let mut replay = PatchLayers::default();
        let builtin = encode_patch(7, &[SetFsCounter(true)]).unwrap();
        for layers in [&mut live, &mut replay] {
            layers.replay(APPLY, &builtin).unwrap();
        }
        let first = 41u64.to_le_bytes();
        let second = 42u64.to_le_bytes();
        for config in [first, second] {
            let change = live.set_process("worker", &config).unwrap();
            let (kind, bytes) = change.record();
            assert_eq!(
                change.process_target(),
                Some(("worker", Some(config.as_slice())))
            );
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(replay, live);
        }
        assert_eq!(
            live.revert(9).unwrap().process_target(),
            Some(("worker", Some(first.as_slice())))
        );
        assert_eq!(
            live.revert(8).unwrap().process_target(),
            Some(("worker", Some(second.as_slice())))
        );
        let wrong = Layer::process(8, "worker", &second).unwrap().encode();
        assert_eq!(replay.replay(REVERT, &wrong), Err(Error::InvalidData));
        for id in [8, 9] {
            let change = live.revert(id).unwrap();
            let (kind, bytes) = change.record();
            change.commit();
            replay.replay(kind, &bytes).unwrap();
            assert_eq!(replay, live);
        }
        assert_eq!(live.process_config("worker"), None);
        assert!(live.effective().fs_counter);
        assert_eq!(live.next_id(), Ok(10));
    }

    #[test]
    fn malformed_process_records_never_commit() {
        let mut layers = PatchLayers::default();
        for name in ["", ".", "..", "../worker"] {
            assert!(layers.set_process(name, &[]).is_err());
        }
        assert!(layers.set_process("worker", &[1]).is_err());
        assert!(layers.set_process("worker", &[0; 464]).is_err());
        let (_, mut bytes) = layers.set_process("worker", &[0; 8]).unwrap().record();
        for len in 0..bytes.len() {
            assert!(layers.replay(APPLY, &bytes[..len]).is_err());
        }
        bytes[13] ^= 1;
        assert!(layers.replay(APPLY, &bytes).is_err());
        assert_eq!(layers, PatchLayers::default());
    }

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
            assert_eq!(change.record(), (kind, bytes.to_vec()));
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
