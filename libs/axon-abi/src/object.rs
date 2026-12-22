/// Globally unique kernel object identity. Zero is reserved for absent links.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Koid(u64);
impl Koid {
    pub const INVALID: Self = Self(0);
    pub const fn from_raw(raw: u64) -> Option<Self> {
        if raw == 0 { None } else { Some(Self(raw)) }
    }
    pub const fn as_raw(self) -> u64 {
        self.0
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjKind {
    Scope = 1,
    Process = 2,
    Thread = 3,
    Vmo = 4,
    Vmar = 5,
    Endpoint = 6,
    Slot = 7,
    Channel = 8,
    Notification = 9,
    Port = 10,
    Irq = 11,
    Resource = 12,
    SchedContext = 13,
    DebugLog = 14,
    DmaPin = 15,
    Pager = 16,
}
impl ObjKind {
    /// Validate a wire integer before constructing an enum value.
    pub const fn from_raw(raw: u32) -> Option<Self> {
        Some(match raw {
            1 => Self::Scope,
            2 => Self::Process,
            3 => Self::Thread,
            4 => Self::Vmo,
            5 => Self::Vmar,
            6 => Self::Endpoint,
            7 => Self::Slot,
            8 => Self::Channel,
            9 => Self::Notification,
            10 => Self::Port,
            11 => Self::Irq,
            12 => Self::Resource,
            13 => Self::SchedContext,
            14 => Self::DebugLog,
            15 => Self::DmaPin,
            16 => Self::Pager,
            _ => return None,
        })
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjInfoTopic {
    Basic = 1,
}
pub const OBJECT_LAST_HANDLE_CLOSED: u32 = 1;
/// The owning Scope has permanently withdrawn object authority. Resource
/// cleanup may still be in flight; signals::DISPOSED marks its hook completion.
pub const OBJECT_SCOPE_CLOSED: u32 = 1 << 1;

/// Snapshot counters may change immediately after inspection. All fields have
/// fixed wire widths; padding is avoided so copies never expose kernel bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub koid: Koid,
    pub scope: Koid,
    pub signals: u64,
    pub handles: u64,
    pub kind: ObjKind,
    pub flags: u32,
}

pub mod signals {
    pub const READABLE: u64 = 1 << 0;
    pub const WRITABLE: u64 = 1 << 1;
    pub const PEER_CLOSED: u64 = 1 << 2;
    pub const SIGNALED: u64 = 1 << 3;
    pub const TERMINATED: u64 = 1 << 4;
    pub const DISPOSING: u64 = 1 << 5;
    pub const DISPOSED: u64 = 1 << 6;
    pub const PEER_CHANGED: u64 = 1 << 7;
}
