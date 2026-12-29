use crate::services::block_axi;
use alloc::rc::Rc;
use axon_abi::{Handle, Rights, Status, channel::Side, signals};
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;
use core::cell::RefCell;

pub const ENTRIES: usize = 8;
pub const ENTRY: usize = 64;
pub const BUFFER: u64 = 4096;
pub const MAX_QUEUES: usize = 8;
const MAX_REQUESTS_PER_POLL: usize = 4;

pub fn layout() -> Result<axon_abi::channel::Layout, Status> {
    axon_abi::channel::Layout::new(ENTRIES as u64, ENTRY as u64)
}

pub(crate) struct Queue {
    generation: u64,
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
                if !axon_vfsd::valid_read(
                    request.lba,
                    request.len,
                    request.buf_off,
                    BUFFER,
                    self.worker.borrow().sector_count(),
                ) {
                    block_axi::IoDone {
                        transferred: 0,
                        error: Some(block_axi::DeviceError::OutOfRange),
                    }
                } else {
                    let mut bytes = alloc::vec![0; len];
                    let mut result = Ok(());
                    let mut sector = request.lba;
                    for chunk in bytes.chunks_mut(crate::block_wire::MAX_READ) {
                        if let Err(error) = self.worker.borrow_mut().read_sectors(sector, chunk) {
                            result = Err(error);
                            break;
                        }
                        sector += (chunk.len() / axon_vfsd::SECTOR_SIZE) as u64;
                    }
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
            block_axi::Operation::Flush => block_axi::IoDone {
                transferred: 0,
                error: Some(block_axi::DeviceError::Io {
                    code: Status::NOT_SUPPORTED.as_raw().unsigned_abs() as u32,
                }),
            },
        };
        let mut entry = [0; ENTRY];
        let mut ring = self.channel.ring_buffer()?;
        ring.push_message(&done, &mut entry)?;
        self.channel.notify()
    }

    pub(crate) fn poll(&mut self) -> Result<bool, Status> {
        if self.worker.borrow().generation() != Some(self.generation) {
            return Ok(false);
        }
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
        for _ in 0..MAX_REQUESTS_PER_POLL {
            let request = {
                let mut ring = self.channel.ring_buffer()?;
                if ring.writable()? == 0 {
                    return Ok(!closed);
                }
                match ring.pop_message::<block_axi::IoOp>(&mut scratch) {
                    Ok(request) => request,
                    Err(Status::SHOULD_WAIT) => return Ok(!closed),
                    Err(error) => return Err(error),
                }
            };
            self.complete(request)?;
        }
        Ok(!closed)
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_QUEUES, MAX_REQUESTS_PER_POLL};

    #[test]
    fn admission_limits_are_bounded() {
        assert_eq!(MAX_QUEUES, 8);
        assert_eq!(MAX_REQUESTS_PER_POLL, 4);
    }
}

pub fn open(
    parent: Handle,
    region: Handle,
    buffer: OwnedHandle,
    worker: Rc<RefCell<crate::devices::BlockWorker>>,
) -> Result<(OwnedHandle, Queue), Status> {
    let generation = worker.borrow().generation().ok_or(Status::BAD_STATE)?;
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
        generation,
        channel: mapped,
        buffer,
        worker,
        _owner: owner,
    };
    Ok((grant, queue))
}
