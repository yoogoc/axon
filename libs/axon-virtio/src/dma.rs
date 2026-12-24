//! A split virtqueue and its bounce buffer in an exclusive coherent DMA window.
//! One outstanding chain per queue; RX and TX run independently.
use crate::{DESC_NEXT, DESC_WRITE, Error, RegisterIo, Transport};
use core::{
    ptr,
    sync::atomic::{Ordering, fence},
};

const COUNT: usize = 8;
const AVAIL: usize = COUNT * 16;
const USED: usize = 160;
pub const DATA: usize = 256;
pub const CAPACITY: usize = 4096 - DATA;

pub struct Mmio(usize);
impl Mmio {
    /// # Safety
    /// `base` must be an exclusively assigned, 4-byte aligned, Device-mapped
    /// virtio transport covering 512 bytes for the lifetime of this object.
    pub unsafe fn new(base: usize) -> Self {
        assert_eq!(base % 4, 0);
        Self(base)
    }
    fn register(&self, offset: usize) -> *mut u32 {
        assert!(offset < 512 && offset.is_multiple_of(4));
        (self.0 + offset) as *mut u32
    }
}
impl RegisterIo for Mmio {
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: register checks width and alignment within the assigned window.
        u32::from_le(unsafe { ptr::read_volatile(self.register(offset)) })
    }
    fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: same bounds as read32; the driver owns this transport.
        unsafe { ptr::write_volatile(self.register(offset), value.to_le()) }
    }
}

#[derive(Clone, Copy)]
pub struct Buffer {
    pub offset: usize,
    pub len: usize,
    pub writable: bool,
}

pub struct Queue {
    page: usize,
    physical: u64,
    capacity: usize,
    pub(crate) index: u32,
    sequence: u16,
    pending: Option<u32>,
}
impl Queue {
    /// # Safety
    /// `page` must exclusively map the aligned, zeroed coherent DMA frame at
    /// `physical`. Retain the frame until the device has completed reset, even
    /// if a submission fails. No other queue may program this index.
    pub unsafe fn attach<R: RegisterIo>(
        device: &mut Transport<R>,
        index: u32,
        page: usize,
        physical: u64,
    ) -> Result<Self, Error> {
        // SAFETY: the caller supplies exactly one coherent frame.
        unsafe { Self::attach_window(device, index, page, physical, 1) }
    }
    /// # Safety
    /// As for `attach`, but all `pages` frames must be contiguous in both
    /// address spaces, exclusive to this queue and pinned through reset.
    pub unsafe fn attach_window<R: RegisterIo>(
        device: &mut Transport<R>,
        index: u32,
        page: usize,
        physical: u64,
        pages: usize,
    ) -> Result<Self, Error> {
        let queue = unsafe { Self::adopt(index, page, physical, pages)? };
        Self::configure(device, index, physical)?;
        Ok(queue)
    }

    pub fn configure<R: RegisterIo>(
        device: &mut Transport<R>,
        index: u32,
        physical: u64,
    ) -> Result<(), Error> {
        if physical == 0 || !physical.is_multiple_of(4096) || physical.checked_add(4096).is_none() {
            return Err(Error::InvalidBuffer);
        }
        device.program_queue(
            index,
            COUNT as u32,
            physical,
            physical + AVAIL as u64,
            physical + USED as u64,
        )
    }

    /// # Safety
    /// Same ownership and pinning requirements as `attach_window`. The supervisor
    /// must configure this exact fresh ring before any submissions are notified.
    pub unsafe fn adopt(
        index: u32,
        page: usize,
        physical: u64,
        pages: usize,
    ) -> Result<Self, Error> {
        if !(1..=4).contains(&pages) {
            return Err(Error::InvalidBuffer);
        }
        let size = pages * 4096;
        if page == 0
            || physical == 0
            || !page.is_multiple_of(4096)
            || !physical.is_multiple_of(4096)
            || physical.checked_add(size as u64).is_none()
            || page.checked_add(size).is_none()
        {
            return Err(Error::InvalidBuffer);
        }
        Ok(Self {
            page,
            physical,
            capacity: size - DATA,
            index,
            sequence: 0,
            pending: None,
        })
    }
    fn store16(&self, offset: usize, value: u16) {
        // SAFETY: internal callers use aligned offsets in the ring metadata.
        unsafe { ptr::write_volatile((self.page + offset) as *mut u16, value.to_le()) }
    }
    fn load16(&self, offset: usize) -> u16 {
        // SAFETY: the used index is an aligned field within the DMA page.
        u16::from_le(unsafe { ptr::read_volatile((self.page + offset) as *const u16) })
    }
    fn load32(&self, offset: usize) -> u32 {
        // SAFETY: used element fields are aligned and bounded by COUNT.
        u32::from_le(unsafe { ptr::read_volatile((self.page + offset) as *const u32) })
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    fn check(&self, offset: usize, len: usize) -> Result<(), Error> {
        if offset > self.capacity || len > self.capacity - offset {
            return Err(Error::InvalidBuffer);
        }
        if self.pending.is_some() {
            return Err(Error::QueueUnavailable);
        }
        Ok(())
    }
    pub fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        self.check(offset, bytes.len())?;
        for (i, &byte) in bytes.iter().enumerate() {
            // SAFETY: checked bounce range, not owned by the device.
            unsafe { ptr::write_volatile((self.page + DATA + offset + i) as *mut u8, byte) }
        }
        Ok(())
    }
    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), Error> {
        self.check(offset, bytes.len())?;
        for (i, byte) in bytes.iter_mut().enumerate() {
            // SAFETY: checked bounce range after ownership returned.
            *byte = unsafe { ptr::read_volatile((self.page + DATA + offset + i) as *const u8) };
        }
        Ok(())
    }
    pub fn submit<R: RegisterIo>(
        &mut self,
        device: &mut Transport<R>,
        chain: &[Buffer],
    ) -> Result<(), Error> {
        self.publish(chain)?;
        device.notify_queue(self.index);
        Ok(())
    }

    pub fn publish(&mut self, chain: &[Buffer]) -> Result<(), Error> {
        if chain.is_empty() || chain.len() > COUNT {
            return Err(Error::InvalidQueueSize);
        }
        let mut writable = 0;
        for (i, buf) in chain.iter().enumerate() {
            self.check(buf.offset, buf.len)?;
            if buf.len == 0 || (!buf.writable && writable != 0) {
                return Err(Error::InvalidBuffer);
            }
            let mut flags = 0;
            if buf.writable {
                flags |= DESC_WRITE;
                writable += buf.len as u32;
            }
            if i + 1 < chain.len() {
                flags |= DESC_NEXT;
            }
            let base = self.page + 16 * i;
            let addr = self.physical + (DATA + buf.offset) as u64;
            // SAFETY: the first COUNT aligned descriptors precede the avail ring.
            unsafe {
                ptr::write_volatile(base as *mut u64, addr.to_le());
                ptr::write_volatile((base + 8) as *mut u32, (buf.len as u32).to_le());
            }
            self.store16(16 * i + 12, flags);
            self.store16(16 * i + 14, (i + 1) as u16);
        }
        self.store16(AVAIL + 4 + 2 * (self.sequence as usize % COUNT), 0);
        self.pending = Some(writable);
        fence(Ordering::Release);
        self.store16(AVAIL + 2, self.sequence.wrapping_add(1));
        fence(Ordering::SeqCst);
        Ok(())
    }
    pub fn poll(&mut self) -> Result<Option<usize>, Error> {
        let Some(max_len) = self.pending else {
            return Ok(None);
        };
        let used = self.load16(USED + 2);
        if used == self.sequence {
            return Ok(None);
        }
        fence(Ordering::Acquire);
        let offset = USED + 4 + 8 * (self.sequence as usize % COUNT);
        let len = self.load32(offset + 4);
        if used != self.sequence.wrapping_add(1) || self.load32(offset) != 0 || len > max_len {
            return Err(Error::InvalidCompletion);
        }
        self.sequence = used;
        self.pending = None;
        Ok(Some(len as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio;
    struct Registers(u32);
    impl RegisterIo for Registers {
        fn read32(&self, offset: usize) -> u32 {
            match offset {
                mmio::MAGIC_VALUE => mmio::MAGIC,
                mmio::VERSION => 2,
                mmio::DEVICE_ID => 1,
                mmio::QUEUE_NUM_MAX => 8,
                _ => 0,
            }
        }
        fn write32(&mut self, offset: usize, value: u32) {
            if offset == mmio::QUEUE_NOTIFY {
                self.0 = value;
            }
        }
    }
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    #[test]
    fn supervisor_notifies_only_after_driver_publishes() {
        let mut device = Transport::new(Registers(99)).unwrap();
        let mut page = Page([0; 4096]);
        assert_eq!(
            Queue::configure(&mut device, 0, 4097),
            Err(Error::InvalidBuffer)
        );
        Queue::configure(&mut device, 0, 4096).unwrap();
        let mut queue = unsafe { Queue::adopt(0, page.0.as_mut_ptr() as usize, 4096, 1) }.unwrap();
        let chain = [Buffer {
            offset: 0,
            len: 16,
            writable: true,
        }];
        queue.publish(&chain).unwrap();
        assert_eq!(device.io.0, 99);
        assert_eq!(page.0[AVAIL + 2], 1);
        assert_eq!(queue.publish(&chain), Err(Error::QueueUnavailable));
        device.notify_queue(0);
        assert_eq!(device.io.0, 0);
    }
    #[test]
    fn bounce_window_stops_at_the_last_exclusive_frame() {
        let mut device = Transport::new(Registers(0)).unwrap();
        let mut pages = [const { Page([0; 4096]) }; 5];
        let base = pages.as_mut_ptr() as usize;
        for (addr, pa, count) in [
            (base, 4096, 0),
            (base, 4096, 5),
            (usize::MAX - 8191, 4096, 4),
            (base, u64::MAX - 8191, 4),
        ] {
            // SAFETY: invalid geometry must be rejected before any DMA access.
            assert!(matches!(
                unsafe { Queue::attach_window(&mut device, 0, addr, pa, count) },
                Err(Error::InvalidBuffer)
            ));
        }
        // SAFETY: four adjacent test pages with a fifth as a canary.
        let mut q = unsafe { Queue::attach_window(&mut device, 0, base, 4096, 4) }.unwrap();
        assert_eq!(q.capacity(), 4 * 4096 - DATA);
        q.write(CAPACITY - 1, &[1, 2]).unwrap();
        q.write(q.capacity() - 1, &[3]).unwrap();
        assert_eq!(
            q.write(q.capacity() - 1, &[4, 5]),
            Err(Error::InvalidBuffer)
        );
        assert_eq!(pages[0].0[4095], 1);
        assert_eq!(pages[1].0[0], 2);
        assert_eq!(pages[3].0[4095], 3);
        assert_eq!(pages[4].0, [0; 4096]);
    }

    #[test]
    fn validates_ownership_wrap_and_device_response() {
        let mut device = Transport::new(Registers(0)).unwrap();
        let mut page = Page([0; 4096]);
        // SAFETY: this test supplies a zero page and simulates all device writes.
        let mut q =
            unsafe { Queue::attach(&mut device, 1, page.0.as_mut_ptr() as usize, 0x8000) }.unwrap();
        assert_eq!(q.write(usize::MAX, &[0]), Err(Error::InvalidBuffer));
        q.sequence = u16::MAX;
        page.0[USED + 2..USED + 4].copy_from_slice(&u16::MAX.to_le_bytes());
        q.submit(
            &mut device,
            &[Buffer {
                offset: 4,
                len: 32,
                writable: true,
            }],
        )
        .unwrap();
        assert_eq!(device.io.0, 1);
        assert_eq!(page.0[..8], 0x8104u64.to_le_bytes());
        assert_eq!(q.poll(), Ok(None));
        assert_eq!(q.write(0, &[1]), Err(Error::QueueUnavailable));
        page.0[USED + 2..USED + 4].fill(0);
        page.0[USED + 8 + 7 * 8] = 33;
        assert_eq!(q.poll(), Err(Error::InvalidCompletion));
        core::hint::black_box(&mut page.0)[USED + 8 + 7 * 8] = 32;
        assert_eq!(q.poll(), Ok(Some(32)));
        q.write(0, &[1]).unwrap();
    }
}
