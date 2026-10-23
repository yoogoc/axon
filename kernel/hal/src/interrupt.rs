#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqNum(pub u32);
#[derive(Clone, Copy, Debug)]
pub enum IpiTarget {
    ThisCpu,
    AllOther,
    Cpu(u32),
}
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum IpiKind {
    Reschedule = 0,
    TlbShootdown = 1,
    Stop = 2,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    OutOfRange,
    UnsupportedCpu,
}

pub trait IrqController {
    fn enable(&self, irq: IrqNum) -> Result<(), IrqError>;
    fn disable(&self, irq: IrqNum) -> Result<(), IrqError>;
    fn ack(&self) -> Option<IrqNum>;
    fn eoi(&self, irq: IrqNum);
    fn send_ipi(&self, target: IpiTarget, kind: IpiKind) -> Result<(), IrqError>;
}
