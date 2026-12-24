use crate::devices::VirtioSlot;
use axon_abi::Status;
use core::ptr::{read_volatile, write_volatile};

fn read(address: usize) -> u32 {
    let register = (super::mmu::IO_BASE as usize + address) as *const u32;
    u32::from_le(unsafe { read_volatile(register) })
}

fn write(address: usize, value: u32) {
    let register = (super::mmu::IO_BASE as usize + address) as *mut u32;
    unsafe { write_volatile(register, value.to_le()) };
}

impl VirtioSlot {
    pub fn read(self, offset: u64) -> Result<u32, Status> {
        self.read_address(offset)
            .map(read)
            .ok_or(Status::ACCESS_DENIED)
    }

    pub fn write(self, offset: u64, value: u32, queues: u32) -> Result<(), Status> {
        let register = self
            .write_address(offset, value, queues)
            .ok_or(Status::ACCESS_DENIED)?;
        write(register, value);
        Ok(())
    }

    pub fn configure(self, index: u32, pages: &[u64]) -> Result<(), Status> {
        let addresses = Self::queue_addresses(index, pages).ok_or(Status::INVALID_ARGS)?;
        let base = self.base();
        if read(base + 0x70) != 11 {
            return Err(Status::BAD_STATE);
        }
        write(base + 0x30, index);
        if read(base + 0x34) < 8 || read(base + 0x44) != 0 {
            return Err(Status::BAD_STATE);
        }
        write(base + 0x38, 8);
        for (offset, address) in [0x80, 0x90, 0xa0].into_iter().zip(addresses) {
            write(base + offset, address as u32);
            write(base + offset + 4, (address >> 32) as u32);
        }
        write(base + 0x44, 1);
        Ok(())
    }
}
