use crate::services::block_axi;
use alloc::rc::Rc;
use axon_abi::{Handle, Rights, Status, channel::Side, signals};
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;
use core::cell::RefCell;

pub const ENTRIES: usize = 8;
pub const ENTRY: usize = 64;
pub const BUFFER: u64 = 4096;

fn valid_read(lba: u64, len: u32, buf_off: u32, sectors: u64) -> bool {
    let len = u64::from(len);
    len != 0
        && len.is_multiple_of(axon_vfsd::SECTOR_SIZE as u64)
        && u64::from(buf_off)
            .checked_add(len)
            .is_some_and(|end| end <= BUFFER)
        && lba < sectors
        && len / axon_vfsd::SECTOR_SIZE as u64 <= sectors - lba
}

pub fn layout() -> Result<axon_abi::channel::Layout, Status> {
    axon_abi::channel::Layout::new(ENTRIES as u64, ENTRY as u64)
}

pub(crate) struct Queue {
    channel: MappedChannel,
    buffer: OwnedHandle,
    worker: Rc<RefCell<crate::devices::BlockWorker>>,
    _owner: OwnedHandle,
}

impl Queue {
    fn complete(&mut self, request: block_axi::IoOp) -> Result<(), Status> {
        let done = match request.operation {
            block_axi::Operation::Read => {
                let len = request.len as usize;
                if !valid_read(
                    request.lba,
                    request.len,
                    request.buf_off,
                    self.worker.borrow().sector_count(),
                ) {
                    block_axi::IoDone {
                        transferred: 0,
                        error: Some(block_axi::DeviceError::OutOfRange),
                    }
                } else {
                    let mut bytes = alloc::vec![0; len];
                    let result = self
                        .worker
                        .borrow_mut()
                        .read_sectors(request.lba, &mut bytes);
                    match result {
                        Ok(()) => {
                            let status = unsafe {
                                axon_sys::vmo_write(
                                    self.buffer.as_handle(),
                                    request.buf_off as u64,
                                    bytes.as_ptr() as u64,
                                    bytes.len() as u64,
                                )
                            };
                            match status {
                                Ok(()) => block_axi::IoDone {
                                    transferred: request.len,
                                    error: None,
                                },
                                Err(error) => block_axi::IoDone {
                                    transferred: 0,
                                    error: Some(block_axi::DeviceError::Io {
                                        code: error.as_raw().unsigned_abs() as u32,
                                    }),
                                },
                            }
                        }
                        Err(error) => block_axi::IoDone {
                            transferred: 0,
                            error: Some(block_axi::DeviceError::Io {
                                code: error.as_raw().unsigned_abs() as u32,
                            }),
                        },
                    }
                }
            }
            block_axi::Operation::Write => block_axi::IoDone {
                transferred: 0,
                error: Some(block_axi::DeviceError::Io {
                    code: Status::ACCESS_DENIED.as_raw().unsigned_abs() as u32,
                }),
            },
            block_axi::Operation::Flush => match self.worker.borrow_mut().flush() {
                Ok(()) => block_axi::IoDone {
                    transferred: 0,
                    error: None,
                },
                Err(error) => block_axi::IoDone {
                    transferred: 0,
                    error: Some(block_axi::DeviceError::Io {
                        code: error.as_raw().unsigned_abs() as u32,
                    }),
                },
            },
        };
        let mut entry = [0; ENTRY];
        let mut ring = self.channel.ring_buffer()?;
        ring.push_message(&done, &mut entry)?;
        self.channel.notify()
    }

    pub(crate) fn poll(&mut self) -> Result<bool, Status> {
        let mut scratch = [0; ENTRY];
        let closed = unsafe { axon_sys::chan_take(self.channel.end().as_handle()) }
            .map(|bits| bits & signals::PEER_CLOSED != 0)
            .or_else(|error| {
                if error == Status::SHOULD_WAIT {
                    Ok(false)
                } else {
                    Err(error)
                }
            })?;
        loop {
            let request = {
                let mut ring = self.channel.ring_buffer()?;
                match ring.pop_message::<block_axi::IoOp>(&mut scratch) {
                    Ok(request) => request,
                    Err(Status::SHOULD_WAIT) => return Ok(!closed),
                    Err(error) => return Err(error),
                }
            };
            self.complete(request)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::valid_read;

    #[test]
    fn read_bounds_require_aligned_nonempty_in_range_buffer() {
        assert!(valid_read(0, 512, 0, 8));
        assert!(valid_read(7, 512, 3584, 8));
        assert!(!valid_read(0, 0, 0, 8));
        assert!(!valid_read(0, 511, 0, 8));
        assert!(!valid_read(8, 512, 0, 8));
        assert!(!valid_read(7, 1024, 0, 8));
        assert!(!valid_read(0, 512, 3585, 8));
    }

    #[test]
    fn read_bounds_reject_overflowing_offsets() {
        assert!(!valid_read(0, 512, u32::MAX, u64::MAX));
    }
}

pub fn open(
    parent: Handle,
    region: Handle,
    buffer: OwnedHandle,
    worker: Rc<RefCell<crate::devices::BlockWorker>>,
) -> Result<(OwnedHandle, Queue), Status> {
    let layout = layout()?;
    let owner =
        unsafe { OwnedHandle::from_raw(axon_sys::scope_create(parent, 128 << 10, 8, 8, 1)?) };
    let (server, client) = unsafe {
        axon_sys::chan_create(
            owner.as_handle(),
            layout.entries().into(),
            layout.entry_size() as u64,
        )
        .map(|(a, b)| (OwnedHandle::from_raw(a), OwnedHandle::from_raw(b)))?
    };
    let grant = client.restrict(Rights::MAP | Rights::WAIT | Rights::SIGNAL | Rights::TRANSFER)?;
    let mapped = unsafe { MappedChannel::map(region, server, layout, Side::A)? };
    let queue = Queue {
        channel: mapped,
        buffer,
        worker,
        _owner: owner,
    };
    Ok((grant, queue))
}
