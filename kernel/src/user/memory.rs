use super::Region;
use axon_abi::Status;
use axon_hal::{frame::PAGE_SIZE, paging::PageTable, user_access::UserPtr};
use axon_syscall::UserMemory;
use axon_vm::vmar::FaultAccess;

#[derive(Clone, Copy)]
pub(super) struct Missing {
    pub address: u64,
    pub access: FaultAccess,
}
pub(super) struct Memory<'a> {
    pub(super) root: &'a Region,
    pub pending: Option<Missing>,
}
impl<'a> Memory<'a> {
    pub fn new(root: &'a Region) -> Self {
        Self {
            root,
            pending: None,
        }
    }
    fn prepare(&mut self, address: u64, len: usize, access: FaultAccess) -> Result<(), Status> {
        let range = UserPtr::<u8>::new(address)
            .slice(len)
            .byte_range(super::Table::user_range())
            .map_err(|_| Status::INVALID_ADDRESS)?;
        if range.is_empty() {
            return Ok(());
        }
        let mut page = range.start & !(PAGE_SIZE as u64 - 1);
        while page < range.end {
            if let Err(error) = self.root.fault(page, access) {
                if error == Status::SHOULD_WAIT {
                    self.pending = Some(Missing {
                        address: page,
                        access,
                    });
                }
                return Err(
                    if [
                        Status::ACCESS_DENIED,
                        Status::NOT_FOUND,
                        Status::INVALID_ARGS,
                    ]
                    .contains(&error)
                    {
                        Status::INVALID_ADDRESS
                    } else {
                        error
                    },
                );
            }
            page += PAGE_SIZE as u64;
        }
        Ok(())
    }
}
impl UserMemory for Memory<'_> {
    fn read(&mut self, address: u64, output: &mut [u8]) -> Result<(), Status> {
        self.prepare(address, output.len(), FaultAccess::Read)?;
        self.root.copy_from_user(output, UserPtr::new(address))
    }
    fn write(&mut self, address: u64, input: &[u8]) -> Result<(), Status> {
        self.prepare(address, input.len(), FaultAccess::Write)?;
        self.root.copy_to_user(UserPtr::new(address), input)
    }
}
