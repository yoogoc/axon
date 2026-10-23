use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign};

/// An untrusted, process-local handle value. Construction does not validate it;
/// the receiving process's table checks its index, generation and check bits.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Handle(u32);
impl Handle {
    pub const INVALID: Self = Self(0);
    pub const fn from_raw(value: u32) -> Self {
        Self(value)
    }
    pub const fn as_raw(self) -> u32 {
        self.0
    }
}

/// Closed set of capability permissions. Unknown ABI bits are rejected rather
/// than silently granting future authority to an older kernel.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rights(u32);
impl Rights {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const EXEC: Self = Self(1 << 2);
    pub const MAP: Self = Self(1 << 3);
    pub const DUP: Self = Self(1 << 4);
    pub const TRANSFER: Self = Self(1 << 5);
    pub const SIGNAL: Self = Self(1 << 6);
    pub const WAIT: Self = Self(1 << 7);
    pub const REVOKE: Self = Self(1 << 8);
    pub const INSPECT: Self = Self(1 << 9);
    pub const MANAGE: Self = Self(1 << 10);
    pub const ALL: Self = Self((1 << 11) - 1);

    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }
    pub const fn bits(self) -> u32 {
        self.0
    }
    /// Whether all requested rights are present. NONE always succeeds.
    pub const fn contains(self, requested: Self) -> bool {
        self.0 & requested.0 == requested.0
    }
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub const fn without(self, removed: Self) -> Self {
        Self(self.0 & !removed.0)
    }
}
impl BitOr for Rights {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}
impl BitOrAssign for Rights {
    fn bitor_assign(&mut self, other: Self) {
        *self = self.union(other);
    }
}
impl BitAnd for Rights {
    type Output = Self;
    fn bitand(self, other: Self) -> Self {
        self.intersection(other)
    }
}
impl BitAndAssign for Rights {
    fn bitand_assign(&mut self, other: Self) {
        *self = self.intersection(other);
    }
}
