#![allow(dead_code)]
use super::{Error, SplitQueue, Transport};
pub const BLOCK_DEVICE_ID: u32 = 2;
pub const NET_DEVICE_ID: u32 = 1;
pub const CONSOLE_DEVICE_ID: u32 = 3;
pub const RNG_DEVICE_ID: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockOp {
    Read,
    Write,
    Flush,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRequest {
    pub op: BlockOp,
    pub sector: u64,
    pub length: u32,
    pub buffer: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockStatus {
    Ok,
    IoError,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockCompletion {
    pub request: BlockRequest,
    pub status: BlockStatus,
    pub bytes: u32,
}

impl BlockRequest {
    pub const fn read(sector: u64, length: u32, buffer: u64) -> Self {
        Self {
            op: BlockOp::Read,
            sector,
            length,
            buffer,
        }
    }
    pub const fn write(sector: u64, length: u32, buffer: u64) -> Self {
        Self {
            op: BlockOp::Write,
            sector,
            length,
            buffer,
        }
    }
    pub const fn flush() -> Self {
        Self {
            op: BlockOp::Flush,
            sector: 0,
            length: 0,
            buffer: 0,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverError {
    WrongDevice,
    Transport(Error),
    Queue(Error),
}
pub struct VirtioBlk<R, const N: usize> {
    transport: Transport<R>,
    queue: SplitQueue<N>,
}
impl<R: super::RegisterIo, const N: usize> VirtioBlk<R, N> {
    pub fn new(transport: Transport<R>) -> Result<Self, DriverError> {
        if transport.info().device_id != BLOCK_DEVICE_ID {
            return Err(DriverError::WrongDevice);
        }
        Ok(Self {
            transport,
            queue: SplitQueue::new(),
        })
    }
    pub fn submit(
        &mut self,
        request: BlockRequest,
        descriptor: super::Descriptor,
    ) -> Result<(), DriverError> {
        if !matches!(request.op, BlockOp::Flush) && request.length == 0 {
            return Err(DriverError::Queue(Error::InvalidQueueSize));
        }
        self.queue.submit(0, descriptor).map_err(DriverError::Queue)
    }
    pub fn complete(
        &mut self,
        request: BlockRequest,
        status: BlockStatus,
        bytes: u32,
    ) -> BlockCompletion {
        BlockCompletion {
            request,
            status,
            bytes,
        }
    }
    pub fn submit_read(&mut self, descriptor: super::Descriptor) -> Result<(), DriverError> {
        self.submit(
            BlockRequest::read(0, descriptor.len, descriptor.addr),
            descriptor,
        )
    }
    pub fn submit_read_and_notify(
        &mut self,
        descriptor: super::Descriptor,
    ) -> Result<(), DriverError> {
        self.submit_read(descriptor)
    }

    pub fn transport(&self) -> &Transport<R> {
        &self.transport
    }
    pub fn pending(&self) -> usize {
        self.queue.pending()
    }
}
pub struct VirtioNet<R, const N: usize> {
    transport: Transport<R>,
    rx: SplitQueue<N>,
    tx: SplitQueue<N>,
}
impl<R: super::RegisterIo, const N: usize> VirtioNet<R, N> {
    pub fn new(transport: Transport<R>) -> Result<Self, DriverError> {
        if transport.info().device_id != NET_DEVICE_ID {
            return Err(DriverError::WrongDevice);
        }
        Ok(Self {
            transport,
            rx: SplitQueue::new(),
            tx: SplitQueue::new(),
        })
    }
    pub fn submit_tx(&mut self, descriptor: super::Descriptor) -> Result<(), DriverError> {
        self.tx.submit(0, descriptor).map_err(DriverError::Queue)
    }
    pub fn pending_tx(&self) -> usize {
        self.tx.pending()
    }
    pub fn transport(&self) -> &Transport<R> {
        &self.transport
    }
    pub fn pending_rx(&self) -> usize {
        self.rx.pending()
    }
}
pub struct VirtioConsole<R> {
    transport: Transport<R>,
}
impl<R: super::RegisterIo> VirtioConsole<R> {
    pub fn new(transport: Transport<R>) -> Result<Self, DriverError> {
        if transport.info().device_id != CONSOLE_DEVICE_ID {
            return Err(DriverError::WrongDevice);
        }
        Ok(Self { transport })
    }
    pub fn transport(&self) -> &Transport<R> {
        &self.transport
    }
}

pub struct VirtioRng<R> {
    transport: Transport<R>,
}
impl<R: super::RegisterIo> VirtioRng<R> {
    pub fn new(transport: Transport<R>) -> Result<Self, DriverError> {
        if transport.info().device_id != RNG_DEVICE_ID {
            return Err(DriverError::WrongDevice);
        }
        Ok(Self { transport })
    }
    pub fn transport(&self) -> &Transport<R> {
        &self.transport
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake {
        regs: [u32; 64],
    }
    impl Fake {
        fn new(id: u32) -> Self {
            let mut f = Self { regs: [0; 64] };
            f.regs[0] = super::super::mmio::MAGIC;
            f.regs[1] = 2;
            f.regs[2] = id;
            f
        }
    }
    impl super::super::RegisterIo for Fake {
        fn read32(&self, o: usize) -> u32 {
            self.regs[o / 4]
        }
        fn write32(&mut self, o: usize, v: u32) {
            self.regs[o / 4] = v;
        }
    }
    #[test]
    fn builds_block_requests() {
        assert_eq!(BlockRequest::read(4, 512, 0x1000).sector, 4);
        let completion = BlockCompletion {
            request: BlockRequest::flush(),
            status: BlockStatus::Ok,
            bytes: 0,
        };
        assert_eq!(completion.status, BlockStatus::Ok);
    }
    #[test]
    fn selects_driver_by_device_id() {
        assert!(
            VirtioBlk::<_, 2>::new(Transport::new(Fake::new(BLOCK_DEVICE_ID)).unwrap()).is_ok()
        );
        assert!(VirtioNet::<_, 2>::new(Transport::new(Fake::new(NET_DEVICE_ID)).unwrap()).is_ok());
    }
    #[test]
    fn selects_console_and_rng_drivers() {
        assert!(VirtioConsole::new(Transport::new(Fake::new(CONSOLE_DEVICE_ID)).unwrap()).is_ok());
        assert!(VirtioRng::new(Transport::new(Fake::new(RNG_DEVICE_ID)).unwrap()).is_ok());
    }
}
