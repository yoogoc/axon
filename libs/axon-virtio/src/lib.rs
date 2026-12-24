#![no_std]

pub mod block;
pub mod dma;
pub mod drivers;
pub mod net;
pub mod rng;

pub mod mmio {
    pub const MAGIC_VALUE: usize = 0x000;
    pub const VERSION: usize = 0x004;
    pub const DEVICE_ID: usize = 0x008;
    pub const VENDOR_ID: usize = 0x00c;
    pub const DEVICE_FEATURES: usize = 0x010;
    pub const DEVICE_FEATURES_SEL: usize = 0x014;
    pub const DRIVER_FEATURES: usize = 0x020;
    pub const DRIVER_FEATURES_SEL: usize = 0x024;
    pub const QUEUE_SEL: usize = 0x030;
    pub const QUEUE_NUM_MAX: usize = 0x034;
    pub const QUEUE_NUM: usize = 0x038;
    pub const QUEUE_READY: usize = 0x044;
    pub const QUEUE_NOTIFY: usize = 0x050;
    pub const INTERRUPT_STATUS: usize = 0x060;
    pub const INTERRUPT_ACK: usize = 0x064;
    pub const STATUS: usize = 0x070;
    pub const QUEUE_DESC_LOW: usize = 0x080;
    pub const QUEUE_DESC_HIGH: usize = 0x084;
    pub const QUEUE_DRIVER_LOW: usize = 0x090;
    pub const QUEUE_DRIVER_HIGH: usize = 0x094;
    pub const QUEUE_DEVICE_LOW: usize = 0x0a0;
    pub const QUEUE_DEVICE_HIGH: usize = 0x0a4;
    pub const CONFIG_GENERATION: usize = 0x0fc;
    pub const CONFIG: usize = 0x100;
    pub const MAGIC: u32 = 0x7472_6976;
    pub const VERSION_2: u32 = 2;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidMagic,
    UnsupportedVersion,
    NoDevice,
    QueueUnavailable,
    InvalidQueueSize,
    ResetTimeout,
    FeaturesRejected,
    InvalidCompletion,
    InvalidBuffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device_id: u32,
    pub vendor_id: u32,
}

pub trait RegisterIo {
    fn read32(&self, offset: usize) -> u32;
    fn write32(&mut self, offset: usize, value: u32);
}

pub struct Transport<R> {
    io: R,
    info: DeviceInfo,
    negotiated: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsedElement {
    pub id: u32,
    pub len: u32,
}

pub const DESC_NEXT: u16 = 1;
pub const DESC_WRITE: u16 = 2;
pub const STATUS_FAILED: u32 = 128;
pub const STATUS_FEATURES_OK: u32 = 8;
const DRIVER_READY: u32 = 1 | 2 | STATUS_FEATURES_OK | 4;
pub struct DmaBuffer {
    pub address: u64,
    pub length: u32,
}
impl DmaBuffer {
    pub const fn new(address: u64, length: u32) -> Option<Self> {
        if address == 0 || length == 0 || address.checked_add(length as u64).is_none() {
            None
        } else {
            Some(Self { address, length })
        }
    }
    pub const fn descriptor(self, flags: u16) -> Descriptor {
        Descriptor {
            addr: self.address,
            len: self.length,
            flags,
            next: 0,
        }
    }

    pub const fn end_address(self) -> Option<u64> {
        self.address.checked_add(self.length as u64)
    }
}

pub struct SplitQueue<const N: usize> {
    descriptors: [Option<Descriptor>; N],
    available: [u16; N],
    available_len: usize,
    used: [Option<(Descriptor, UsedElement)>; N],
    used_len: usize,
}

impl<const N: usize> Default for SplitQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> SplitQueue<N> {
    pub const fn new() -> Self {
        Self {
            descriptors: [None; N],
            available: [0; N],
            available_len: 0,
            used: [None; N],
            used_len: 0,
        }
    }

    pub fn submit(&mut self, index: u16, descriptor: Descriptor) -> Result<(), Error> {
        if index as usize >= N
            || self.descriptors[index as usize].is_some()
            || self.available_len == N
        {
            return Err(Error::QueueUnavailable);
        }
        self.descriptors[index as usize] = Some(descriptor);
        self.available[self.available_len] = index;
        self.available_len += 1;
        Ok(())
    }

    pub fn next_available(&mut self) -> Option<u16> {
        if self.available_len == 0 {
            return None;
        }
        let index = self.available[0];
        self.available.copy_within(1..self.available_len, 0);
        self.available_len -= 1;
        Some(index)
    }
    pub fn take_completed(&mut self) -> Option<UsedElement> {
        self.reclaim_completed().map(|(_, element)| element)
    }
    pub fn reclaim_completed(&mut self) -> Option<(Descriptor, UsedElement)> {
        if self.used_len == 0 {
            return None;
        }
        let completion = self.used[0].take();
        self.used.copy_within(1..self.used_len, 0);
        self.used_len -= 1;
        self.used[self.used_len] = None;
        completion
    }

    pub fn complete(&mut self, element: UsedElement) -> Result<Descriptor, Error> {
        if element.id as usize >= N || self.used_len == N {
            return Err(Error::QueueUnavailable);
        }
        let descriptor = self.descriptors[element.id as usize]
            .take()
            .ok_or(Error::QueueUnavailable)?;
        // Device completion order is independent of descriptor index. Keep
        // each pair together even if the index is reused before reclamation.
        self.used[self.used_len] = Some((descriptor, element));
        self.used_len += 1;
        Ok(descriptor)
    }

    pub const fn pending(&self) -> usize {
        self.available_len
    }
    pub const fn completed(&self) -> usize {
        self.used_len
    }
}

impl<R: RegisterIo> Transport<R> {
    pub fn new(io: R) -> Result<Self, Error> {
        if io.read32(mmio::MAGIC_VALUE) != mmio::MAGIC {
            return Err(Error::InvalidMagic);
        }
        if io.read32(mmio::VERSION) != mmio::VERSION_2 {
            return Err(Error::UnsupportedVersion);
        }
        let device_id = io.read32(mmio::DEVICE_ID);
        if device_id == 0 {
            return Err(Error::NoDevice);
        }
        Ok(Self {
            info: DeviceInfo {
                device_id,
                vendor_id: io.read32(mmio::VENDOR_ID),
            },
            io,
            negotiated: 0,
        })
    }
    pub fn registers(&self) -> &R {
        &self.io
    }
    pub fn info(&self) -> DeviceInfo {
        self.info
    }
    pub fn set_status(&mut self, status: u32) {
        if status & STATUS_FEATURES_OK == 0 {
            self.negotiated = 0;
        }
        self.io.write32(mmio::STATUS, status);
    }
    pub fn status(&self) -> u32 {
        self.io.read32(mmio::STATUS)
    }
    pub fn features_accepted(&self) -> bool {
        self.status() & STATUS_FEATURES_OK != 0
    }
    pub fn failed(&self) -> bool {
        self.status() & STATUS_FAILED != 0
    }
    pub fn reset(&mut self) -> Result<(), Error> {
        self.set_status(0);
        for _ in 0..100_000 {
            if self.status() == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::ResetTimeout)
    }
    /// Negotiate before publishing any queues. Modern MMIO requires VERSION_1.
    pub fn initialize(&mut self, required: u64, optional: u64) -> Result<u64, Error> {
        const VERSION_1: u64 = 1 << 32;
        self.reset()?;
        self.set_status(1);
        self.set_status(1 | 2);
        let required = required | VERSION_1;
        self.io.write32(mmio::DEVICE_FEATURES_SEL, 0);
        let low = u64::from(self.io.read32(mmio::DEVICE_FEATURES));
        self.io.write32(mmio::DEVICE_FEATURES_SEL, 1);
        let supported = low | (u64::from(self.io.read32(mmio::DEVICE_FEATURES)) << 32);
        if supported & required != required {
            self.set_status(1 | 2 | STATUS_FAILED);
            return Err(Error::FeaturesRejected);
        }
        let negotiated = supported & (required | optional);
        for bank in 0..2 {
            self.io.write32(mmio::DRIVER_FEATURES_SEL, bank);
            self.io
                .write32(mmio::DRIVER_FEATURES, (negotiated >> (32 * bank)) as u32);
        }
        self.set_status(1 | 2 | STATUS_FEATURES_OK);
        if !self.features_accepted() || self.failed() {
            self.set_status(self.status() | STATUS_FAILED);
            return Err(Error::FeaturesRejected);
        }
        self.negotiated = negotiated;
        Ok(negotiated)
    }
    /// Features accepted by both sides since the last reset, not all offered bits.
    pub fn negotiated_features(&self) -> u64 {
        self.negotiated
    }
    pub fn driver_ready(&mut self) -> Result<(), Error> {
        if self.status() != (1 | 2 | STATUS_FEATURES_OK) {
            return Err(Error::FeaturesRejected);
        }
        self.set_status(DRIVER_READY);
        Ok(())
    }
    /// Retry the whole snapshot if the device changes its configuration.
    /// Bound retries so a busy or faulty device cannot stall a polled driver.
    pub fn read_config_stable<T>(&self, read: impl Fn(&Self) -> T) -> Option<T> {
        for _ in 0..8 {
            let generation = self.io.read32(mmio::CONFIG_GENERATION);
            let value = read(self);
            if generation == self.io.read32(mmio::CONFIG_GENERATION) {
                return Some(value);
            }
        }
        None
    }
    pub fn config32(&self, offset: usize) -> u32 {
        assert!(offset < 0x100 && offset.is_multiple_of(4));
        self.io.read32(mmio::CONFIG + offset)
    }
    pub fn select_queue(&mut self, index: u32, size: u32) -> Result<(), Error> {
        self.io.write32(mmio::QUEUE_SEL, index);
        let max = self.io.read32(mmio::QUEUE_NUM_MAX);
        if max == 0 {
            return Err(Error::QueueUnavailable);
        }
        if size == 0 || size > max || !size.is_power_of_two() {
            return Err(Error::InvalidQueueSize);
        }
        self.io.write32(mmio::QUEUE_NUM, size);
        Ok(())
    }

    pub fn program_queue(
        &mut self,
        index: u32,
        size: u32,
        desc: u64,
        driver: u64,
        device: u64,
    ) -> Result<(), Error> {
        self.select_queue(index, size)?;
        self.io.write32(mmio::QUEUE_DESC_LOW, desc as u32);
        self.io.write32(mmio::QUEUE_DESC_HIGH, (desc >> 32) as u32);
        self.io.write32(mmio::QUEUE_DRIVER_LOW, driver as u32);
        self.io
            .write32(mmio::QUEUE_DRIVER_HIGH, (driver >> 32) as u32);
        self.io.write32(mmio::QUEUE_DEVICE_LOW, device as u32);
        self.io
            .write32(mmio::QUEUE_DEVICE_HIGH, (device >> 32) as u32);
        self.io.write32(mmio::QUEUE_READY, 1);
        Ok(())
    }

    pub fn interrupt_status(&self) -> u32 {
        self.io.read32(mmio::INTERRUPT_STATUS)
    }
    pub fn acknowledge_interrupt(&mut self, status: u32) {
        self.io.write32(mmio::INTERRUPT_ACK, status);
    }
    pub fn notify_queue(&mut self, index: u32) {
        self.io.write32(mmio::QUEUE_NOTIFY, index);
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
            f.regs[0] = mmio::MAGIC;
            f.regs[1] = 2;
            f.regs[2] = id;
            f.regs[3] = 7;
            f.regs[0x34 / 4] = 8;
            f
        }
    }
    impl RegisterIo for Fake {
        fn read32(&self, o: usize) -> u32 {
            self.regs[o / 4]
        }
        fn write32(&mut self, o: usize, v: u32) {
            self.regs[o / 4] = v;
        }
    }
    #[test]
    fn validates_handshake() {
        assert_eq!(Transport::new(Fake::new(2)).unwrap().info().device_id, 2);
        assert!(matches!(Transport::new(Fake::new(0)), Err(Error::NoDevice)));
    }
    #[test]
    fn modern_transport_requires_version_and_defers_driver_ok() {
        let mut io = Fake::new(2);
        io.regs[mmio::DEVICE_FEATURES / 4] = 0x21;
        let mut transport = Transport::new(io).unwrap();
        assert!(transport.driver_ready().is_err());
        assert_eq!(transport.initialize(0x20, 0x80), Ok((1 << 32) | 0x20));
        assert_eq!(transport.status(), 11);
        assert_eq!(transport.io.read32(mmio::DRIVER_FEATURES_SEL), 1);
        assert_eq!(transport.io.read32(mmio::DRIVER_FEATURES), 1);
        transport.driver_ready().unwrap();
        assert_eq!(transport.status(), 15);
        assert_eq!(transport.initialize(2, 0), Err(Error::FeaturesRejected));
        assert!(transport.failed());
        transport.io.regs[mmio::DEVICE_FEATURES / 4] = 0;
        assert_eq!(transport.initialize(0, 0), Err(Error::FeaturesRejected));
    }
    #[test]
    fn rejects_dma_address_overflow() {
        assert!(DmaBuffer::new(u64::MAX - 1, 4).is_none());
        assert_eq!(
            DmaBuffer::new(0x1000, 4096).unwrap().end_address(),
            Some(0x2000)
        );
    }
    #[test]
    fn reclaim_preserves_out_of_order_and_reused_descriptors() {
        let mut queue = SplitQueue::<4>::new();
        let a = DmaBuffer::new(0x1000, 64).unwrap().descriptor(0);
        let b = DmaBuffer::new(0x2000, 32).unwrap().descriptor(0);
        let c = DmaBuffer::new(0x3000, 16).unwrap().descriptor(0);
        queue.submit(1, a).unwrap();
        queue.submit(3, b).unwrap();
        assert_eq!(queue.next_available(), Some(1));
        assert_eq!(queue.next_available(), Some(3));
        let first = UsedElement { id: 3, len: 32 };
        let second = UsedElement { id: 1, len: 64 };
        let third = UsedElement { id: 3, len: 16 };
        queue.complete(first).unwrap();
        queue.complete(second).unwrap();
        queue.submit(3, c).unwrap();
        assert_eq!(queue.next_available(), Some(3));
        queue.complete(third).unwrap();
        assert_eq!(queue.reclaim_completed(), Some((b, first)));
        assert_eq!(queue.take_completed(), Some(second));
        assert_eq!(queue.reclaim_completed(), Some((c, third)));
        assert_eq!(queue.reclaim_completed(), None);
    }
    #[test]
    fn split_queue_submits_and_completes() {
        let mut queue = SplitQueue::<2>::new();
        let descriptor = Descriptor {
            addr: 0x1000,
            len: 512,
            flags: DESC_NEXT,
            next: 1,
        };
        queue.submit(0, descriptor).unwrap();
        assert_eq!(queue.pending(), 1);
        assert_eq!(queue.next_available(), Some(0));
        assert_eq!(queue.pending(), 0);
        assert_eq!(
            queue.complete(UsedElement { id: 0, len: 512 }).unwrap(),
            descriptor
        );
        assert_eq!(queue.completed(), 1);
    }
}
