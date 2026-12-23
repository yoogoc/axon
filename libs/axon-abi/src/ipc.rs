//! Architecture-independent IPC wire format. No implicit padding crosses EL0.
use crate::Status;

/// A generation-zero pseudo-handle, valid only for IPC_CALL on the current
/// interceptor thread while its one-shot continuation is outstanding.
pub const NEXT: crate::Handle = crate::Handle::from_raw(1);
pub const INLINE_BYTES: usize = 64;
pub const IPC_BUFFER_BYTES: usize = 4096;
/// One page per live scheduler slot below the user address-space ceiling.
pub const IPC_WINDOW_END: u64 = 1 << 47;
pub const fn buffer_address(slot: u64) -> Option<u64> {
    if slot >= IPC_WINDOW_END / IPC_BUFFER_BYTES as u64 - 1 {
        return None;
    }
    Some(IPC_WINDOW_END - (slot + 1) * IPC_BUFFER_BYTES as u64)
}
pub const MAX_HANDLES: usize = 64;
/// Bound both the thread's saved reply table and each Endpoint's pending replies.
pub const MAX_DEFERRED_REPLIES: usize = 64;
/// Badge followed by two MsgHeader words, then payload and u32 handle values.
pub const FRAME_PREFIX: usize = 24;
pub const MAX_FRAME: usize = FRAME_PREFIX + IPC_BUFFER_BYTES + MAX_HANDLES * 4;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MsgHeader {
    pub protocol: u32,
    pub method: u16,
    pub flags: u16,
    pub len: u32,
    pub handles: u8,
    pub reserved: [u8; 3],
}
const _: () = assert!(core::mem::size_of::<MsgHeader>() == 16);
impl MsgHeader {
    pub const ONEWAY: u16 = 1;
    pub const HAS_HANDLES: u16 = 2;

    pub fn validate(&self) -> Result<(), Status> {
        if self.reserved != [0; 3]
            || self.flags & !(Self::ONEWAY | Self::HAS_HANDLES) != 0
            || (self.flags & Self::HAS_HANDLES != 0) != (self.handles != 0)
            || self.handles as usize > MAX_HANDLES
            || self.len as usize > IPC_BUFFER_BYTES
        {
            return Err(Status::INVALID_ARGS);
        }
        Ok(())
    }
    pub fn words(self) -> Result<[u64; 2], Status> {
        self.validate()?;
        Ok([
            self.protocol as u64 | (self.method as u64) << 32 | (self.flags as u64) << 48,
            self.len as u64 | (self.handles as u64) << 32,
        ])
    }
    pub fn from_words([lo, hi]: [u64; 2]) -> Result<Self, Status> {
        let header = Self {
            protocol: lo as u32,
            method: (lo >> 32) as u16,
            flags: (lo >> 48) as u16,
            len: hi as u32,
            handles: (hi >> 32) as u8,
            reserved: [(hi >> 40) as u8, (hi >> 48) as u8, (hi >> 56) as u8],
        };
        header.validate()?;
        Ok(header)
    }
    /// Unused register bytes are cleared even when the final word is partial.
    pub fn inline_words(&self, payload: &[u8]) -> Result<[u64; 8], Status> {
        self.validate()?;
        if payload.len() != self.len as usize || payload.len() > INLINE_BYTES {
            return Err(Status::INVALID_ARGS);
        }
        let mut words = [0; 8];
        for (word, chunk) in words.iter_mut().zip(payload.chunks(8)) {
            let mut bytes = [0; 8];
            bytes[..chunk.len()].copy_from_slice(chunk);
            *word = u64::from_le_bytes(bytes);
        }
        Ok(words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn header_roundtrip_and_limits() {
        let h = MsgHeader {
            protocol: u32::MAX,
            method: 42,
            flags: 3,
            len: 4096,
            handles: 64,
            reserved: [0; 3],
        };
        let [lo, hi] = h.words().unwrap();
        assert_eq!(MsgHeader::from_words([lo, hi]), Ok(h));
        for bad in [
            [lo, hi + 1],
            [lo, hi | (1 << 40)],
            [lo, hi | (1 << 32)],
            [0, hi],
            [lo, 0],
            [1 << 63, 0],
        ] {
            assert_eq!(MsgHeader::from_words(bad), Err(Status::INVALID_ARGS));
        }
    }
    #[test]
    fn inline_payload_is_zero_extended() {
        for len in 0..=64 {
            let h = MsgHeader {
                len,
                ..Default::default()
            };
            let words = h.inline_words(&[0xab; 64][..len as usize]).unwrap();
            for i in 0..64 {
                assert_eq!(
                    words[i / 8].to_le_bytes()[i % 8],
                    if i < len as usize { 0xab } else { 0 }
                );
            }
        }
        let h = MsgHeader {
            len: 65,
            ..Default::default()
        };
        assert_eq!(h.inline_words(&[0; 65]), Err(Status::INVALID_ARGS));
        assert_eq!(h.inline_words(&[]), Err(Status::INVALID_ARGS));
    }
}

/// Explicit register IPC extension. The dual marker leaves ordinary native
/// calls (including nonzero SVC immediates) on their existing ABI.
pub const REGISTER_TAG: u64 = 0x4158_4f4e_4950_4301;
pub const REGISTER_SVC: u16 = 0x4158;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterMessage {
    pub header: MsgHeader,
    pub words: [u64; 8],
    pub badge: u64,
}
impl RegisterMessage {
    pub fn new(header: MsgHeader, payload: &[u8]) -> Result<Self, Status> {
        if header.handles != 0 {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            header,
            words: header.inline_words(payload)?,
            badge: 0,
        })
    }
}
