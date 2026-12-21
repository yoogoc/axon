use crate::devices::PsciMethod;

/// PSCI 0.2 function IDs (SMCCC64 conduit).
const PSCI_CPU_ON_64: u64 = 0xc400_0003;
const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;

/// PSCI return codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i64)]
pub enum PsciError {
    InvalidParameters = -2,
    Denied = -3,
    AlreadyOn = -4,
    OnPending = -5,
    InternalFailure = -6,
    NotPresent = -7,
    Disabled = -8,
    InvalidAddress = -9,
    Unknown = -256,
}

impl PsciError {
    fn from_status(status: i64) -> Result<(), Self> {
        match status {
            0 => Ok(()),
            -2 => Err(Self::InvalidParameters),
            -3 => Err(Self::Denied),
            -4 => Err(Self::AlreadyOn),
            -5 => Err(Self::OnPending),
            -6 => Err(Self::InternalFailure),
            -7 => Err(Self::NotPresent),
            -8 => Err(Self::Disabled),
            -9 => Err(Self::InvalidAddress),
            _ => Err(Self::Unknown),
        }
    }
}

/// Boot a secondary CPU. `mpidr` is the target's affinity from DTB,
/// `entry_pa` the physical address of the entry point, and `context` an
/// opaque value passed through to the entry in x0.
pub fn cpu_on(
    method: PsciMethod,
    mpidr: u64,
    entry_pa: u64,
    context: u64,
) -> Result<(), PsciError> {
    let status: i64;
    // SAFETY: PSCI 0.2 CPU_ON. The caller guarantees `entry_pa` is a valid
    // physical address with an executable mapping. SMCCC permits caller-saved
    // GPR clobbers; x1–x3 carry the target MPIDR, entry address and context.
    unsafe {
        match method {
            PsciMethod::Hvc => {
                core::arch::asm!(
                    "hvc #0",
                    inout("x0") PSCI_CPU_ON_64 => status,
                    in("x1") mpidr,
                    in("x2") entry_pa,
                    in("x3") context,
                    clobber_abi("C"),
                );
            }
            PsciMethod::Smc => {
                core::arch::asm!(
                    "smc #0",
                    inout("x0") PSCI_CPU_ON_64 => status,
                    in("x1") mpidr,
                    in("x2") entry_pa,
                    in("x3") context,
                    clobber_abi("C"),
                );
            }
        }
    }
    PsciError::from_status(status)
}

pub fn system_off(method: PsciMethod) -> ! {
    let _irq = crate::sync::disable_interrupts();
    let status: u64;
    // SAFETY: PSCI 0.2 SYSTEM_OFF, with the conduit supplied by the DTB. SMCCC
    // permits caller-saved GPR clobbers. This call normally never returns.
    unsafe {
        match method {
            PsciMethod::Hvc => {
                core::arch::asm!("dsb sy", "hvc #0", inout("x0") PSCI_SYSTEM_OFF => status, clobber_abi("C"))
            }
            PsciMethod::Smc => {
                core::arch::asm!("dsb sy", "smc #0", inout("x0") PSCI_SYSTEM_OFF => status, clobber_abi("C"))
            }
        }
    }
    panic!("PSCI SYSTEM_OFF returned {status:#x}");
}
