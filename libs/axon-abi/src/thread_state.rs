//! Fixed native register images for thread_read_state/thread_write_state.
//! Selectors are architecture-independent; the selected native architecture
//! determines its image layout. All fields use little-endian byte order. Bytes
//! must be decoded explicitly: user buffers are not aligned Rust references.
use crate::Status;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadStateFlavor {
    General = 1,
    FloatingPoint = 2,
}
impl ThreadStateFlavor {
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::General),
            2 => Some(Self::FloatingPoint),
            _ => None,
        }
    }
}

/// AArch64 general state. `flags` carries NZCV only; the kernel validates PC/SP
/// and controls all other return PSTATE bits. TLS words are ordinary user data.
/// Parsing the byte layout is not permission or return-state validation.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64GeneralState {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub flags: u64,
    pub tpidr: u64,
    pub tpidrro: u64,
}
impl Arm64GeneralState {
    pub const BYTE_LEN: usize = 288;
    pub fn to_bytes(self) -> [u8; Self::BYTE_LEN] {
        let mut bytes = [0; Self::BYTE_LEN];
        for (i, word) in self
            .x
            .into_iter()
            .chain([self.sp, self.pc, self.flags, self.tpidr, self.tpidrro])
            .enumerate()
        {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Status> {
        if bytes.len() != Self::BYTE_LEN {
            return Err(Status::INVALID_ARGS);
        }
        let word = |i: usize| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
        Ok(Self {
            x: core::array::from_fn(word),
            sp: word(31),
            pc: word(32),
            flags: word(33),
            tpidr: word(34),
            tpidrro: word(35),
        })
    }
}

/// Q0..Q31, low/high u64 halves, FPCR/FPSR and eight reserved zero bytes.
/// The hardware defines implemented/RAZ FP control semantics on restoration.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64FpState {
    pub q: [[u64; 2]; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    reserved: [u32; 2],
}
impl Arm64FpState {
    pub const BYTE_LEN: usize = 528;
    pub const ZERO: Self = Self {
        q: [[0; 2]; 32],
        fpcr: 0,
        fpsr: 0,
        reserved: [0; 2],
    };
    pub fn to_bytes(self) -> [u8; Self::BYTE_LEN] {
        let mut bytes = [0; Self::BYTE_LEN];
        for (i, word) in self.q.into_iter().flatten().enumerate() {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        bytes[512..516].copy_from_slice(&self.fpcr.to_le_bytes());
        bytes[516..520].copy_from_slice(&self.fpsr.to_le_bytes());
        bytes
    }
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Status> {
        if bytes.len() != Self::BYTE_LEN || bytes[520..].iter().any(|&byte| byte != 0) {
            return Err(Status::INVALID_ARGS);
        }
        let mut state = Self::ZERO;
        state.q = core::array::from_fn(|i| {
            core::array::from_fn(|half| {
                let offset = i * 16 + half * 8;
                u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
            })
        });
        state.fpcr = u32::from_le_bytes(bytes[512..516].try_into().unwrap());
        state.fpsr = u32::from_le_bytes(bytes[516..520].try_into().unwrap());
        Ok(state)
    }
}
const _: () = {
    assert!(core::mem::size_of::<ThreadStateFlavor>() == 4);
    assert!(core::mem::size_of::<Arm64GeneralState>() == Arm64GeneralState::BYTE_LEN);
    assert!(core::mem::offset_of!(Arm64GeneralState, sp) == 248);
    assert!(core::mem::offset_of!(Arm64GeneralState, pc) == 256);
    assert!(core::mem::offset_of!(Arm64GeneralState, flags) == 264);
    assert!(core::mem::offset_of!(Arm64GeneralState, tpidr) == 272);
    assert!(core::mem::offset_of!(Arm64GeneralState, tpidrro) == 280);
    assert!(core::mem::size_of::<Arm64FpState>() == Arm64FpState::BYTE_LEN);
    assert!(core::mem::align_of::<Arm64FpState>() == 16);
    assert!(core::mem::offset_of!(Arm64FpState, fpcr) == 512);
    assert!(core::mem::offset_of!(Arm64FpState, fpsr) == 516);
    assert!(core::mem::offset_of!(Arm64FpState, reserved) == 520);
};
