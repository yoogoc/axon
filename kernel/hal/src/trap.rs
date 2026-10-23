#[repr(C)]
#[derive(Debug)]
pub struct TrapFrame {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub elr: u64,
    pub spsr: u64,
    pub esr: u64,
    pub far: u64,
}

const _: () = {
    assert!(core::mem::size_of::<TrapFrame>() == 288);
    assert!(core::mem::offset_of!(TrapFrame, sp_el0) == 248);
    assert!(core::mem::offset_of!(TrapFrame, elr) == 256);
    assert!(core::mem::offset_of!(TrapFrame, far) == 280);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExceptionClass {
    UnknownInstruction,
    FloatingPoint,
    SystemCall,
    InstructionAbort,
    DataAbort,
    Breakpoint,
    Other(u8),
}

pub const fn decode(esr: u64) -> ExceptionClass {
    match ((esr >> 26) & 0x3f) as u8 {
        0x00 => ExceptionClass::UnknownInstruction,
        0x07 => ExceptionClass::FloatingPoint,
        0x15 => ExceptionClass::SystemCall,
        0x20 | 0x21 => ExceptionClass::InstructionAbort,
        0x24 | 0x25 => ExceptionClass::DataAbort,
        0x3c => ExceptionClass::Breakpoint,
        value => ExceptionClass::Other(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decodes_exception_class_without_syndrome_contamination() {
        for (ec, expected) in [
            (0, ExceptionClass::UnknownInstruction),
            (7, ExceptionClass::FloatingPoint),
            (0x15, ExceptionClass::SystemCall),
            (0x20, ExceptionClass::InstructionAbort),
            (0x21, ExceptionClass::InstructionAbort),
            (0x24, ExceptionClass::DataAbort),
            (0x25, ExceptionClass::DataAbort),
            (0x3c, ExceptionClass::Breakpoint),
        ] {
            assert_eq!(decode((ec << 26) | 0x3ffffff), expected);
        }
    }
}
