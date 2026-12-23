//! Synchronous virtio-rng reads on a dedicated split queue.
use crate::{
    Error, RegisterIo, Transport,
    dma::{Buffer, CAPACITY, Queue},
    drivers::RNG_DEVICE_ID,
};

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError<Wait = core::convert::Infallible> {
    Device(Error),
    Wait(Wait),
    Timeout,
}

/// `expired` checks one deadline for the entire read, including short completions.
/// On error discard the output. A timeout leaves ownership with the device;
/// Queue refuses further submissions until completion or transport reset.
pub fn fill<R: RegisterIo>(
    device: &mut Transport<R>,
    queue: &mut Queue,
    out: &mut [u8],
    expired: impl FnMut() -> bool,
) -> Result<(), ReadError> {
    fill_with_wait(device, queue, out, expired, |_| Ok(()))
}

pub fn fill_with_wait<R: RegisterIo, Wait>(
    device: &mut Transport<R>,
    queue: &mut Queue,
    mut out: &mut [u8],
    mut expired: impl FnMut() -> bool,
    mut wait: impl FnMut(&mut Transport<R>) -> Result<(), Wait>,
) -> Result<(), ReadError<Wait>> {
    use ReadError::Device;
    if device.info().device_id != RNG_DEVICE_ID || out.len() > CAPACITY {
        return Err(Device(Error::InvalidBuffer));
    }
    while !out.is_empty() {
        if expired() {
            return Err(ReadError::Timeout);
        }
        let buffer = Buffer {
            offset: 0,
            len: out.len(),
            writable: true,
        };
        queue.submit(device, &[buffer]).map_err(Device)?;
        let len = loop {
            wait(device).map_err(ReadError::Wait)?;
            if let Some(n) = queue.poll().map_err(Device)? {
                break n;
            }
            if expired() {
                return Err(ReadError::Timeout);
            }
            core::hint::spin_loop();
        };
        // Queue::poll rejects lengths larger than the posted descriptor.
        if len == 0 {
            return Err(Device(Error::InvalidCompletion));
        }
        let (sample, rest) = out.split_at_mut(len);
        queue.read(0, sample).map_err(Device)?;
        // Do not leave an earlier caller's sample in the reusable bounce buffer.
        static ZERO: [u8; CAPACITY] = [0; CAPACITY];
        queue.write(0, &ZERO[..len]).map_err(Device)?;
        out = rest;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DESC_WRITE, dma::DATA, mmio};

    #[repr(align(4096))]
    struct Page([u8; 4096]);
    #[derive(Default)]
    struct Registers {
        used: usize,
        posts: usize,
    }
    impl RegisterIo for Registers {
        fn read32(&self, offset: usize) -> u32 {
            match offset {
                mmio::MAGIC_VALUE => mmio::MAGIC,
                mmio::VERSION => 2,
                mmio::DEVICE_ID => RNG_DEVICE_ID,
                mmio::QUEUE_NUM_MAX => 8,
                _ => 0,
            }
        }
        fn write32(&mut self, offset: usize, value: u32) {
            match offset {
                mmio::QUEUE_DEVICE_LOW => self.used = value as usize - 0x8000,
                mmio::QUEUE_NOTIFY => self.posts += 1,
                _ => (),
            }
        }
    }
    fn attach(page: &mut Page) -> (Transport<Registers>, Queue) {
        let mut device = Transport::new(Registers::default()).unwrap();
        // SAFETY: the test owns the zeroed aligned frame and simulates device writes.
        let queue =
            unsafe { Queue::attach(&mut device, 0, page.0.as_mut_ptr() as usize, 0x8000) }.unwrap();
        (device, queue)
    }
    fn complete(page: &mut Page, used: usize, index: usize, len: u32) {
        let offset = used + 8 + (index % 8) * 8;
        page.0[offset..offset + 4].copy_from_slice(&len.to_le_bytes());
        page.0[used + 2..used + 4].copy_from_slice(&(index as u16 + 1).to_le_bytes());
    }

    #[test]
    fn failed_irq_wait_keeps_the_descriptor_owned_by_the_device() {
        let mut page = Page([0; 4096]);
        let (mut device, mut queue) = attach(&mut page);
        let mut output = [42; 8];
        let result = fill_with_wait(
            &mut device,
            &mut queue,
            &mut output,
            || false,
            |transport| {
                assert_eq!(transport.io.posts, 1);
                Err("port closed")
            },
        );
        assert_eq!(result, Err(ReadError::Wait("port closed")));
        assert_eq!(output, [42; 8]);
        assert_eq!(
            fill(&mut device, &mut queue, &mut output, || false),
            Err(ReadError::Device(Error::QueueUnavailable))
        );
    }

    #[test]
    fn short_reads_use_remaining_length_and_scrub_each_completion() {
        let mut page = Page([0; 4096]);
        let (mut device, mut q) = attach(&mut page);
        let used = device.io.used;
        let mut checks = 0;
        for i in 0..6 {
            let mut bytes = [0; 5];
            fill(&mut device, &mut q, &mut bytes, || {
                checks += 1;
                if checks % 2 == 0 {
                    let index = checks / 2 - 1;
                    let (remaining, n) = if index % 2 == 0 { (5u32, 2) } else { (3, 3) };
                    assert_eq!(page.0[8..12], remaining.to_le_bytes());
                    assert_eq!(page.0[12..14], DESC_WRITE.to_le_bytes());
                    assert_eq!(page.0[DATA..DATA + 5], [0; 5]);
                    page.0[DATA..DATA + n].fill(index as u8);
                    complete(&mut page, used, index, n as u32);
                }
                checks > 24
            })
            .unwrap();
            let a = 2 * i;
            assert_eq!(bytes, [a, a, a + 1, a + 1, a + 1]);
        }
        assert_eq!(device.io.posts, 12);
        assert_eq!(page.0[DATA..DATA + 5], [0; 5]);
    }

    #[test]
    fn rejects_zero_and_oversized_completions_and_keeps_timed_out_dma_busy() {
        for n in [Some(0), Some(5), None] {
            let mut page = Page([0; 4096]);
            let (mut device, mut q) = attach(&mut page);
            let used = device.io.used;
            let mut checks = 0;
            let mut bytes = [42; 4];
            let result = fill(&mut device, &mut q, &mut bytes, || {
                checks += 1;
                if checks == 2
                    && let Some(n) = n
                {
                    complete(&mut page, used, 0, n);
                }
                checks > 2
            });
            assert_eq!(bytes, [42; 4]);
            if n.is_some() {
                assert_eq!(result, Err(ReadError::Device(Error::InvalidCompletion)));
            } else {
                assert_eq!(result, Err(ReadError::Timeout));
                assert_eq!(
                    fill(&mut device, &mut q, &mut bytes, || false),
                    Err(ReadError::Device(Error::QueueUnavailable))
                );
                assert_eq!(device.io.posts, 1);
            }
        }
    }
}
