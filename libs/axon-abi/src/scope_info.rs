//! Fixed little-endian scope_info snapshot. Decode bytes explicitly; user
//! buffers may be unaligned and never become references to this Rust layout.
use crate::{Instant, Koid, Status};

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeState {
    Active = 1,
    Disposing = 2,
    Disposed = 3,
}
impl ScopeState {
    pub const fn from_raw(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Active),
            2 => Some(Self::Disposing),
            3 => Some(Self::Disposed),
            _ => None,
        }
    }
}
pub mod disposal_flags {
    pub const HAS_DEADLINE: u32 = 1;
    pub const NOTIFIED: u32 = 1 << 1;
    pub const ACKNOWLEDGED: u32 = 1 << 2;
    pub const FORCED: u32 = 1 << 3;
    pub const GRACE_COMPLETE: u32 = 1 << 4;
    pub const ALL: u32 = (1 << 5) - 1;
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quota {
    pub kernel_bytes: u64,
    pub objects: u64,
    pub handles: u64,
    pub phys_pages: u64,
}
impl Quota {
    fn words(self) -> [u64; 4] {
        [
            self.kernel_bytes,
            self.objects,
            self.handles,
            self.phys_pages,
        ]
    }
}
/// Counters are observational and can change immediately. The object layer
/// samples lifecycle, journal and ledger under separate locks; this snapshot
/// does not promise an atomic tree-wide view or reserve any capacity.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeInfo {
    pub koid: Koid,
    pub parent: Koid,
    pub state: ScopeState,
    pub disposal_flags: u32,
    pub limit: Quota,
    pub used: Quota,
    pub delegated: Quota,
    pub available: Quota,
    pub pending_charges: u64,
    pub effects: u64,
    /// Children still awaiting logical cleanup.
    pub children: u64,
    /// Child accounts, including those awaiting their final resource receipts.
    pub quota_children: u64,
    pub disposer: Koid,
    /// Zero when HAS_DEADLINE is absent; otherwise every u64, including MAX,
    /// denotes a finite absolute nanosecond deadline in the kernel clock domain.
    pub deadline: Instant,
}
impl ScopeInfo {
    pub const BYTE_LEN: usize = 200;
    pub fn to_bytes(self) -> [u8; Self::BYTE_LEN] {
        let mut bytes = [0; Self::BYTE_LEN];
        let words = [
            self.koid.as_raw(),
            self.parent.as_raw(),
            self.state as u64 | ((self.disposal_flags as u64) << 32),
        ]
        .into_iter()
        .chain(self.limit.words())
        .chain(self.used.words())
        .chain(self.delegated.words())
        .chain(self.available.words())
        .chain([
            self.pending_charges,
            self.effects,
            self.children,
            self.quota_children,
            self.disposer.as_raw(),
            self.deadline.0,
        ]);
        for (i, word) in words.enumerate() {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Status> {
        if bytes.len() != Self::BYTE_LEN {
            return Err(Status::INVALID_ARGS);
        }
        let word = |i: usize| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
        let state = ScopeState::from_raw(word(2) as u32).ok_or(Status::INVALID_ARGS)?;
        let flags = (word(2) >> 32) as u32;
        if flags & !disposal_flags::ALL != 0
            || (flags & disposal_flags::HAS_DEADLINE == 0 && word(24) != 0)
        {
            return Err(Status::INVALID_ARGS);
        }
        let quota = |i| Quota {
            kernel_bytes: word(i),
            objects: word(i + 1),
            handles: word(i + 2),
            phys_pages: word(i + 3),
        };
        Ok(Self {
            koid: Koid::from_raw(word(0)).ok_or(Status::INVALID_ARGS)?,
            parent: Koid::from_raw(word(1)).unwrap_or(Koid::INVALID),
            state,
            disposal_flags: flags,
            limit: quota(3),
            used: quota(7),
            delegated: quota(11),
            available: quota(15),
            pending_charges: word(19),
            effects: word(20),
            children: word(21),
            quota_children: word(22),
            disposer: Koid::from_raw(word(23)).unwrap_or(Koid::INVALID),
            deadline: Instant(word(24)),
        })
    }
}
const _: () = {
    assert!(core::mem::size_of::<Quota>() == 32);
    assert!(core::mem::size_of::<ScopeInfo>() == ScopeInfo::BYTE_LEN);
    assert!(core::mem::offset_of!(ScopeInfo, state) == 16);
    assert!(core::mem::offset_of!(ScopeInfo, disposal_flags) == 20);
    assert!(core::mem::offset_of!(ScopeInfo, limit) == 24);
    assert!(core::mem::offset_of!(ScopeInfo, used) == 56);
    assert!(core::mem::offset_of!(ScopeInfo, delegated) == 88);
    assert!(core::mem::offset_of!(ScopeInfo, available) == 120);
    assert!(core::mem::offset_of!(ScopeInfo, pending_charges) == 152);
    assert!(core::mem::offset_of!(ScopeInfo, effects) == 160);
    assert!(core::mem::offset_of!(ScopeInfo, children) == 168);
    assert!(core::mem::offset_of!(ScopeInfo, quota_children) == 176);
    assert!(core::mem::offset_of!(ScopeInfo, disposer) == 184);
    assert!(core::mem::offset_of!(ScopeInfo, deadline) == 192);
};
