#![allow(dead_code)]
use super::{Error, SplitQueue, Transport};
pub const BLOCK_DEVICE_ID: u32 = 2;
pub const NET_DEVICE_ID: u32 = 1;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverError { WrongDevice, Transport(Error), Queue(Error) }
pub struct VirtioBlk<R, const N: usize> { transport: Transport<R>, queue: SplitQueue<N> }
impl<R: super::RegisterIo, const N: usize> VirtioBlk<R, N> {
    pub fn new(transport: Transport<R>) -> Result<Self, DriverError> { if transport.info().device_id != BLOCK_DEVICE_ID { return Err(DriverError::WrongDevice); } Ok(Self { transport, queue: SplitQueue::new() }) }
    pub fn submit_read(&mut self, descriptor: super::Descriptor) -> Result<(), DriverError> { self.queue.submit(0, descriptor).map_err(DriverError::Queue) }
    pub fn transport(&self) -> &Transport<R> { &self.transport }
    pub fn pending(&self) -> usize { self.queue.pending() }
}
pub struct VirtioNet<R, const N: usize> { transport: Transport<R>, rx: SplitQueue<N>, tx: SplitQueue<N> }
impl<R: super::RegisterIo, const N: usize> VirtioNet<R, N> {
    pub fn new(transport: Transport<R>) -> Result<Self, DriverError> { if transport.info().device_id != NET_DEVICE_ID { return Err(DriverError::WrongDevice); } Ok(Self { transport, rx: SplitQueue::new(), tx: SplitQueue::new() }) }
    pub fn submit_tx(&mut self, descriptor: super::Descriptor) -> Result<(), DriverError> { self.tx.submit(0, descriptor).map_err(DriverError::Queue) }
    pub fn pending_tx(&self) -> usize { self.tx.pending() }
    pub fn transport(&self) -> &Transport<R> { &self.transport }
    pub fn pending_rx(&self) -> usize { self.rx.pending() }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Fake { regs: [u32; 64] }
    impl Fake { fn new(id: u32) -> Self { let mut f = Self { regs: [0; 64] }; f.regs[0] = super::super::mmio::MAGIC; f.regs[1] = 2; f.regs[2] = id; f } }
    impl super::super::RegisterIo for Fake { fn read32(&self, o: usize) -> u32 { self.regs[o / 4] } fn write32(&mut self, o: usize, v: u32) { self.regs[o / 4] = v; } }
    #[test] fn selects_driver_by_device_id() { assert!(VirtioBlk::<_, 2>::new(Transport::new(Fake::new(BLOCK_DEVICE_ID)).unwrap()).is_ok()); assert!(VirtioNet::<_, 2>::new(Transport::new(Fake::new(NET_DEVICE_ID)).unwrap()).is_ok()); }
    #[test] fn rejects_wrong_driver() { assert!(matches!(VirtioBlk::<_, 2>::new(Transport::new(Fake::new(NET_DEVICE_ID)).unwrap()), Err(DriverError::WrongDevice))); }
}
