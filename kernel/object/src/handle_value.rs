//! Process-local handle encoding and non-wrapping slot generations.
use axon_abi::{Handle, Status};
use core::num::NonZeroU8;

pub const HANDLE_INDEX_BITS: u32 = 20;
pub const HANDLE_CAPACITY: u32 = 1 << HANDLE_INDEX_BITS;
pub const HANDLE_PAGE_ENTRIES: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandleParts {
    pub index: u32,
    pub generation: NonZeroU8,
}
impl HandleParts {
    pub const fn page(self) -> usize {
        (self.index / HANDLE_PAGE_ENTRIES) as usize
    }
    pub const fn slot(self) -> usize {
        (self.index % HANDLE_PAGE_ENTRIES) as usize
    }
}

/// Four check bits detect common accidental corruption; they are NOT an
/// authentication code. A valid encoding grants nothing without a live entry
/// and successful capability/rights/expiry checks in the receiving table.
/// Keep this codec constant for that table's entire lifetime.
pub struct HandleCodec {
    salt: u8,
}
impl HandleCodec {
    pub const fn new(salt: u8) -> Self {
        Self { salt: salt & 0xf }
    }
    pub const fn encode(&self, parts: HandleParts) -> Result<Handle, Status> {
        if parts.index >= HANDLE_CAPACITY {
            return Err(Status::INVALID_ARGS);
        }
        let payload = parts.index << 12 | (parts.generation.get() as u32) << 4;
        Ok(Handle::from_raw(payload | self.check(payload)))
    }
    pub const fn decode(&self, handle: Handle) -> Result<HandleParts, Status> {
        let value = handle.as_raw();
        if value & 0xf != self.check(value & !0xf) {
            return Err(Status::BAD_HANDLE);
        }
        match NonZeroU8::new((value >> 4) as u8) {
            None => Err(Status::BAD_HANDLE),
            Some(generation) => Ok(HandleParts {
                index: value >> 12,
                generation,
            }),
        }
    }
    const fn check(&self, payload: u32) -> u32 {
        let mut bits = payload >> 4;
        let mut check = self.salt as u32;
        while bits != 0 {
            check ^= bits & 0xf;
            bits >>= 4;
        }
        check
    }
}

/// Owned by the table's write-side metadata. Issue once for every insertion;
/// closing a slot must not reset this counter. At 255 the slot is permanently
/// retired after its final entry closes, so an old handle can never alias a
/// later entry even after arbitrarily many close/open cycles.
#[derive(Debug, Default)]
pub struct SlotGeneration {
    last: u8,
}
impl SlotGeneration {
    pub const fn new() -> Self {
        Self { last: 0 }
    }
    pub fn issue(&mut self) -> Result<NonZeroU8, Status> {
        let next = self.preview()?;
        self.last = next.get();
        Ok(next)
    }
    /// Prepare a fallible insertion without consuming a generation. The table
    /// serializes reservation/issue under its write lock. A batch may release
    /// the lock while reserving a slot with a hidden entry, then must revalidate
    /// that exact entry and this preview before committing with issue().
    pub fn preview(&self) -> Result<NonZeroU8, Status> {
        let next = self.last.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        Ok(NonZeroU8::new(next).unwrap())
    }
    pub const fn exhausted(&self) -> bool {
        self.last == u8::MAX
    }
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(10)]
fn closed_generation_cannot_alias_new_entry() {
    let mut slot = SlotGeneration { last: kani::any() };
    let Some(old) = NonZeroU8::new(kani::any()) else {
        return;
    };
    kani::assume(old.get() <= slot.last);
    let index = kani::any::<u32>() % HANDLE_CAPACITY;
    let codec = HandleCodec::new(kani::any());
    let stale = codec
        .encode(HandleParts {
            index,
            generation: old,
        })
        .unwrap();
    match slot.issue() {
        Ok(generation) => {
            let new = HandleParts { index, generation };
            assert!(generation > old);
            assert_ne!(codec.decode(stale), Ok(new));
            assert_ne!(stale, codec.encode(new).unwrap());
        }
        Err(e) => {
            assert_eq!(e, Status::NO_RESOURCES);
            assert!(slot.exhausted());
        }
    }
}
