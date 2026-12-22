//! Fixed AArch64 FP/SIMD image and lazy-owner policy, testable without hardware.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// Each Q register, low 64 bits followed by high 64 bits.
    pub q: [[u64; 2]; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    padding: [u32; 2],
}
impl State {
    pub const ZERO: Self = Self {
        q: [[0; 2]; 32],
        fpcr: 0,
        fpsr: 0,
        padding: [0; 2],
    };
}
impl crate::user::RegisterImage for State {
    type Buffer = [u8; Self::BYTE_LEN];
    const BYTE_LEN: usize = axon_abi::thread_state::Arm64FpState::BYTE_LEN;
    fn buffer() -> Self::Buffer {
        [0; Self::BYTE_LEN]
    }
    fn encode(&self, output: &mut [u8]) -> Result<(), crate::user::RegisterImageError> {
        if output.len() != Self::BYTE_LEN {
            return Err(crate::user::RegisterImageError::InvalidSize);
        }
        let mut wire = axon_abi::thread_state::Arm64FpState::ZERO;
        wire.q = self.q;
        wire.fpcr = self.fpcr;
        wire.fpsr = self.fpsr;
        output.copy_from_slice(&wire.to_bytes());
        Ok(())
    }
    fn decode(input: &[u8]) -> Result<Self, crate::user::RegisterImageError> {
        use crate::user::RegisterImageError;
        if input.len() != Self::BYTE_LEN {
            return Err(RegisterImageError::InvalidSize);
        }
        let wire = axon_abi::thread_state::Arm64FpState::from_bytes(input)
            .map_err(|_| RegisterImageError::InvalidContents)?;
        let mut state = Self::ZERO;
        state.q = wire.q;
        state.fpcr = wire.fpcr;
        state.fpsr = wire.fpsr;
        Ok(state)
    }
}
const _: () = {
    assert!(core::mem::size_of::<State>() == 528);
    assert!(core::mem::align_of::<State>() == 16);
    assert!(core::mem::offset_of!(State, fpcr) == 512);
    assert!(core::mem::offset_of!(State, fpsr) == 516);
};

/// Switching to an integer-only thread does not evict this owner. Transfer only
/// at first FP use; complete the save/load before publishing the next identity.
pub struct Owner<I> {
    current: Option<I>,
}
impl<I: Copy + Eq> Default for Owner<I> {
    fn default() -> Self {
        Self::new()
    }
}
impl<I: Copy + Eq> Owner<I> {
    pub const fn new() -> Self {
        Self { current: None }
    }
    pub fn current(&self) -> Option<I> {
        self.current
    }
    pub fn owns(&self, id: I) -> bool {
        self.current == Some(id)
    }
    pub fn fault(&mut self, id: I, transfer: impl FnOnce(Option<I>, I)) {
        if !self.owns(id) {
            transfer(self.current, id);
            self.current = Some(id);
        }
    }
    pub fn forget(&mut self, id: I) {
        if self.owns(id) {
            self.current = None;
        }
    }
}
