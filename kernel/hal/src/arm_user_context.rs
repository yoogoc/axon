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
    /// An AArch64 SVC creates this view. The instruction's immediate is ignored:
    /// the call number always comes from x8, never from the syndrome.
    /// The execution loop must separately exclude Linux restricted-mode exits.
    pub fn native_syscall(&mut self, event: Trap) -> Option<NativeCall<'_>> {
        if event.kind == Kind::Synchronous(ExceptionClass::SystemCall)
            && event.syndrome & !0xffff == (0x15 << 26) | (1 << 25)
        {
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
