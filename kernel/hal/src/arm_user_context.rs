//! AArch64 EL0 integer state and return policy, independent of privileged code.
use crate::trap::{self, ExceptionClass};
pub const NZCV: u64 = 0xf000_0000;
pub const USER_END: u64 = 1 << 48;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// Only NZCV is accepted on return to EL0. Privilege, IRQ masking and
    /// privileged access controls are always supplied by the kernel.
    pub flags: u64,
    pub tpidr: u64,
    pub tpidrro: u64,
}
impl crate::user::UserRegisters for State {
    fn valid(&self) -> bool {
        self.validate().is_ok()
    }
}
impl crate::user::RegisterImage for State {
    type Buffer = [u8; Self::BYTE_LEN];
    const BYTE_LEN: usize = axon_abi::thread_state::Arm64GeneralState::BYTE_LEN;
    fn buffer() -> Self::Buffer {
        [0; Self::BYTE_LEN]
    }
    fn encode(&self, output: &mut [u8]) -> Result<(), crate::user::RegisterImageError> {
        if output.len() != Self::BYTE_LEN {
            return Err(crate::user::RegisterImageError::InvalidSize);
        }
        let wire = axon_abi::thread_state::Arm64GeneralState {
            x: self.x,
            sp: self.sp,
            pc: self.pc,
            flags: self.flags & NZCV,
            tpidr: self.tpidr,
            tpidrro: self.tpidrro,
        };
        output.copy_from_slice(&wire.to_bytes());
        Ok(())
    }
    fn decode(input: &[u8]) -> Result<Self, crate::user::RegisterImageError> {
        use crate::user::RegisterImageError;
        if input.len() != Self::BYTE_LEN {
            return Err(RegisterImageError::InvalidSize);
        }
        let wire = axon_abi::thread_state::Arm64GeneralState::from_bytes(input)
            .map_err(|_| RegisterImageError::InvalidContents)?;
        if wire.flags & !NZCV != 0 {
            return Err(RegisterImageError::InvalidContents);
        }
        let state = Self {
            x: wire.x,
            sp: wire.sp,
            pc: wire.pc,
            flags: wire.flags,
            tpidr: wire.tpidr,
            tpidrro: wire.tpidrro,
        };
        state
            .validate()
            .map_err(|_| RegisterImageError::InvalidContents)?;
        Ok(state)
    }
}
impl State {
    pub const fn new(pc: u64, sp: u64, arg0: u64, arg1: u64) -> Self {
        let mut x = [0; 31];
        x[0] = arg0;
        x[1] = arg1;
        Self {
            x,
            sp,
            pc,
            flags: 0,
            tpidr: 0,
            tpidrro: 0,
        }
    }
    pub fn validate(&self) -> Result<(), Error> {
        if !(4096..USER_END).contains(&self.pc) || self.pc & 3 != 0 {
            return Err(Error::InvalidPc);
        }
        if !(4096..=USER_END).contains(&self.sp) || self.sp & 15 != 0 {
            return Err(Error::InvalidStack);
        }
        Ok(())
    }
    pub fn return_pstate(&self, pan: bool) -> u64 {
        (self.flags & NZCV) | (u64::from(pan) << 22)
    }
    /// Capture report metadata without exposing the native register layout to
    /// core supervision. Non-synchronous events and valid SVCs are not reports.
    pub fn exception_info(&self, event: Trap) -> Option<crate::user::UserException> {
        use crate::user::{UserEvent, UserException, UserExceptionKind as ReportKind};
        let Kind::Synchronous(class) = event.kind else {
            return None;
        };
        if event.event() == UserEvent::Syscall {
            return None;
        }
        let kind = match class {
            ExceptionClass::UnknownInstruction => ReportKind::UndefinedInstruction,
            ExceptionClass::InstructionAbort => ReportKind::ExecuteFault,
            ExceptionClass::DataAbort if event.syndrome & 0x3f == 0x21 => ReportKind::Alignment,
            ExceptionClass::DataAbort if event.syndrome & (1 << 6) != 0 => ReportKind::WriteFault,
            ExceptionClass::DataAbort => ReportKind::ReadFault,
            ExceptionClass::Other(0x22 | 0x26) => ReportKind::Alignment,
            ExceptionClass::Breakpoint => ReportKind::Breakpoint,
            _ => ReportKind::Other,
        };
        let address = if matches!(
            class,
            ExceptionClass::InstructionAbort | ExceptionClass::DataAbort
        ) && event.syndrome & (1 << 10) == 0
        {
            event.address
        } else {
            0
        };
        Some(UserException {
            kind,
            syndrome: event.syndrome,
            address,
            pc: self.pc,
        })
    }
    /// Separate ABI: x16 marks the frame, x12 selects the operation, x2-x9
    /// are payload (including x8). Never interpret an ordinary call as IPC.
    pub fn register_ipc(&self, trap: Trap) -> Option<crate::user::RegisterIpc> {
        if trap.event() != crate::user::UserEvent::Syscall
            || trap.syndrome as u16 != axon_abi::ipc::REGISTER_SVC
            || self.x[16] != axon_abi::ipc::REGISTER_TAG
        {
            return None;
        }
        Some(crate::user::RegisterIpc {
            endpoint: self.x[0],
            header: [self.x[1], self.x[10]],
            words: self.x[2..10].try_into().unwrap(),
            deadline: axon_abi::Instant(self.x[11]),
            number: self.x[12],
        })
    }
    pub fn finish_register_ipc(
        &mut self,
        result: Result<axon_abi::ipc::RegisterMessage, axon_abi::Status>,
    ) {
        self.x[..12].fill(0);
        match result {
            Err(status) => self.x[0] = status.as_raw() as u64,
            Ok(message) => {
                let [lo, hi] = message.header.words().expect("validated reply");
                self.x[1] = lo;
                self.x[2..10].copy_from_slice(&message.words);
                self.x[10] = hi;
                self.x[11] = message.badge;
            }
        }
    }
    /// An AArch64 SVC creates this view. The instruction's immediate is ignored:
    /// the call number always comes from x8, never from the syndrome.
    /// The execution loop must separately exclude Linux restricted-mode exits.
    pub fn native_syscall(&mut self, event: Trap) -> Option<NativeCall<'_>> {
        if event.event() == crate::user::UserEvent::Syscall {
            Some(NativeCall(self))
        } else {
            None
        }
    }
}
pub struct NativeCall<'a>(&'a mut State);
impl crate::user::SyscallContext for NativeCall<'_> {
    fn number(&self) -> u64 {
        self.0.x[8]
    }
    fn arguments(&self) -> [u64; 8] {
        self.0.x[..8].try_into().unwrap()
    }
    fn complete(&mut self, registers: [u64; 8]) {
        self.0.x[..8].copy_from_slice(&registers);
    }
}
const _: () = {
    assert!(core::mem::size_of::<State>() == 288);
    assert!(core::mem::offset_of!(State, sp) == 248);
    assert!(core::mem::offset_of!(State, pc) == 256);
    assert!(core::mem::offset_of!(State, tpidr) == 272);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidPc,
    InvalidStack,
    Busy,
    NoAddressSpace,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Synchronous(ExceptionClass),
    Irq,
    Fiq,
    SError,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trap {
    pub kind: Kind,
    pub syndrome: u64,
    pub address: u64,
}
impl Trap {
    pub fn event(self) -> crate::user::UserEvent {
        use crate::user::{MemoryAccess, UserEvent};
        match self.kind {
            Kind::Irq => return UserEvent::Irq,
            Kind::Fiq | Kind::SError => return UserEvent::Fatal,
            Kind::Synchronous(_) => {}
        }
        let esr = self.syndrome;
        if self.kind == Kind::Synchronous(ExceptionClass::SystemCall)
            && esr & !0xffff == (0x15 << 26) | (1 << 25)
        {
            return UserEvent::Syscall;
        }
        // Our 4 KiB, 48-bit EL1 regime handles only lower-EL translation,
        // access-flag and permission faults at levels 0..3. Do not retry
        // address-size/alignment/external aborts or an invalid FAR. S1PTW
        // belongs to a stage-2 walk, not this VMAR. Unknown ISS2 is conservative.
        let ec = (esr >> 26) & 0x3f;
        if esr >> 32 != 0
            || esr & (1 << 25) == 0
            || esr & ((1 << 10) | (1 << 7)) != 0
            || !(4..16).contains(&(esr & 0x3f))
        {
            return UserEvent::Exception;
        }
        let access = match (self.kind, ec) {
            (Kind::Synchronous(ExceptionClass::InstructionAbort), 0x20) => MemoryAccess::Execute,
            (Kind::Synchronous(ExceptionClass::DataAbort), 0x24) => {
                if esr & (1 << 6) != 0 {
                    MemoryAccess::Write
                } else {
                    MemoryAccess::Read
                }
            }
            _ => return UserEvent::Exception,
        };
        UserEvent::PageFault {
            address: self.address,
            access,
        }
    }

    /// Classify only AArch64 EL0 entries. ESR is meaningful for synchronous
    /// exceptions and SError; FAR is exposed only for instruction/data aborts.
    pub fn from_el0(vector: u64, pstate: u64, syndrome: u64, far: u64) -> Option<Self> {
        if !(8..=11).contains(&vector) || pstate & 0x1f != 0 {
            return None;
        }
        let kind = match vector {
            8 => Kind::Synchronous(trap::decode(syndrome)),
            9 => Kind::Irq,
            10 => Kind::Fiq,
            _ => Kind::SError,
        };
        Some(Self {
            kind,
            syndrome: if matches!(vector, 8 | 11) {
                syndrome
            } else {
                0
            },
            address: if matches!(
                kind,
                Kind::Synchronous(ExceptionClass::DataAbort | ExceptionClass::InstructionAbort)
            ) {
                far
            } else {
                0
            },
        })
    }
}
