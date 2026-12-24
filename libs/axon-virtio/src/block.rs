//! Virtio-blk control requests on the native DMA queue.
use crate::{
    Error, RegisterIo, Transport,
    dma::{Buffer, Queue},
};

const GET_ID: u32 = 8;
const READ: u32 = 0;
const HEADER_LEN: usize = 16;
pub const ID_LEN: usize = 20;
const STATUS: usize = HEADER_LEN + ID_LEN;

pub fn publish_write(queue: &mut Queue, sector: u64, data: &[u8; 512]) -> Result<usize, Error> {
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&1u32.to_le_bytes());
    header[8..].copy_from_slice(&sector.to_le_bytes());
    queue.write(0, &header)?;
    queue.write(HEADER_LEN, data)?;
    publish_status(queue, HEADER_LEN + data.len())
}

pub fn publish_flush(queue: &mut Queue) -> Result<usize, Error> {
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&4u32.to_le_bytes());
    queue.write(0, &header)?;
    publish_status(queue, HEADER_LEN)
}

fn publish_status(queue: &mut Queue, offset: usize) -> Result<usize, Error> {
    queue.write(offset, &[0xff])?;
    queue.publish(&[
        Buffer {
            offset: 0,
            len: offset,
            writable: false,
        },
        Buffer {
            offset,
            len: 1,
            writable: true,
        },
    ])?;
    Ok(offset)
}

pub fn submit_read<R: RegisterIo>(
    device: &mut Transport<R>,
    queue: &mut Queue,
    sector: u64,
    bytes: usize,
) -> Result<usize, Error> {
    let status = publish_read(queue, sector, bytes)?;
    device.notify_queue(queue.index);
    Ok(status)
}

pub fn publish_read(queue: &mut Queue, sector: u64, bytes: usize) -> Result<usize, Error> {
    if bytes == 0 || !bytes.is_multiple_of(512) || bytes > queue.capacity() - HEADER_LEN - 1 {
        return Err(Error::InvalidBuffer);
    }
    let status = HEADER_LEN + bytes;
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&READ.to_le_bytes());
    header[8..].copy_from_slice(&sector.to_le_bytes());
    queue.write(0, &header)?;
    queue.write(status, &[0xff])?;
    queue.publish(&[
        Buffer {
            offset: 0,
            len: HEADER_LEN,
            writable: false,
        },
        Buffer {
            offset: HEADER_LEN,
            len: bytes,
            writable: true,
        },
        Buffer {
            offset: status,
            len: 1,
            writable: true,
        },
    ])?;
    Ok(status)
}

pub fn finish_read(
    queue: &Queue,
    written: usize,
    status: usize,
    output: &mut [u8],
) -> Result<(), Error> {
    if output.len() + HEADER_LEN != status || written != output.len() + 1 {
        return Err(Error::InvalidCompletion);
    }
    let mut result = [0];
    queue.read(status, &mut result)?;
    if result[0] != 0 {
        return Err(Error::InvalidCompletion);
    }
    queue.read(HEADER_LEN, output)
}

/// Post VIRTIO_BLK_T_GET_ID on the same request queue as sector reads.
pub fn submit_get_id<R: RegisterIo>(
    device: &mut Transport<R>,
    queue: &mut Queue,
) -> Result<(), Error> {
    publish_get_id(queue)?;
    device.notify_queue(queue.index);
    Ok(())
}

pub fn publish_get_id(queue: &mut Queue) -> Result<(), Error> {
    // Reserved and sector are zero. Clear the reused bounce bytes as a device
    // may write only the serial and its NUL, even with a full used length.
    let mut request = [0; STATUS + 1];
    request[..4].copy_from_slice(&GET_ID.to_le_bytes());
    request[STATUS] = 0xff;
    queue.write(0, &request)?;
    queue.publish(&[
        Buffer {
            offset: 0,
            len: HEADER_LEN,
            writable: false,
        },
        Buffer {
            offset: HEADER_LEN,
            len: ID_LEN,
            writable: true,
        },
        Buffer {
            offset: STATUS,
            len: 1,
            writable: true,
        },
    ])
}

#[derive(Debug, PartialEq, Eq)]
pub enum IdError {
    Unsupported,
    Io,
    InvalidResponse,
}

/// Decode a completed GET_ID for AXI's UTF-8 string, without assuming that
/// a full-width ID has a terminator or that space is padding.
pub fn finish_get_id<'a>(
    queue: &Queue,
    written: usize,
    id: &'a mut [u8; ID_LEN],
) -> Result<&'a str, IdError> {
    let mut status = [0xff];
    queue.read(STATUS, &mut status).map_err(|_| IdError::Io)?;
    match status[0] {
        0 if written == ID_LEN + 1 => (),
        1 => return Err(IdError::Io),
        2 => return Err(IdError::Unsupported),
        _ => return Err(IdError::InvalidResponse),
    }
    queue.read(HEADER_LEN, id).map_err(|_| IdError::Io)?;
    let len = id.iter().position(|&byte| byte == 0).unwrap_or(ID_LEN);
    core::str::from_utf8(&id[..len]).map_err(|_| IdError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DESC_NEXT, DESC_WRITE, dma::DATA, drivers::BLOCK_DEVICE_ID, mmio};

    const PHYSICAL: u64 = 0x8000;
    #[repr(align(4096))]
    struct Page([u8; 4096]);

    #[derive(Default)]
    struct Registers {
        used: usize,
        notified: bool,
    }
    impl RegisterIo for Registers {
        fn read32(&self, offset: usize) -> u32 {
            match offset {
                mmio::MAGIC_VALUE => mmio::MAGIC,
                mmio::VERSION => mmio::VERSION_2,
                mmio::DEVICE_ID => BLOCK_DEVICE_ID,
                mmio::QUEUE_NUM_MAX => 8,
                _ => 0,
            }
        }
        fn write32(&mut self, offset: usize, value: u32) {
            match offset {
                mmio::QUEUE_DEVICE_LOW => self.used = (u64::from(value) - PHYSICAL) as usize,
                mmio::QUEUE_NOTIFY => {
                    assert_eq!(value, 0);
                    self.notified = true;
                }
                _ => (),
            }
        }
    }

    fn submit(page: &mut Page) -> (Queue, usize) {
        let mut device = Transport::new(Registers::default()).unwrap();
        // SAFETY: the caller keeps this aligned zeroed page live for the whole
        // test; only the test simulates the device side of the ring.
        let mut queue = unsafe {
            Queue::attach(&mut device, 0, page.0.as_mut_ptr() as usize, PHYSICAL).unwrap()
        };
        queue.write(0, &[0xa5; 37]).unwrap();
        submit_get_id(&mut device, &mut queue).unwrap();
        assert!(device.io.notified);
        (queue, device.io.used)
    }

    #[test]
    fn posts_get_id_chain_and_clears_previous_sector_bytes() {
        let mut page = Page([0; 4096]);
        let (mut queue, _) = submit(&mut page);
        assert_eq!(queue.poll(), Ok(None));
        let data = PHYSICAL + DATA as u64;
        for (i, (address, len, flags)) in [
            (data, 16u32, DESC_NEXT),
            (data + 16, 20, DESC_NEXT | DESC_WRITE),
            (data + 36, 1, DESC_WRITE),
        ]
        .into_iter()
        .enumerate()
        {
            let desc = &page.0[i * 16..][..16];
            assert_eq!(desc[..8], address.to_le_bytes());
            assert_eq!(desc[8..12], len.to_le_bytes());
            assert_eq!(desc[12..14], flags.to_le_bytes());
            if flags & DESC_NEXT != 0 {
                assert_eq!(desc[14..], ((i + 1) as u16).to_le_bytes());
            }
        }
        assert_eq!(page.0[DATA..DATA + 4], 8u32.to_le_bytes());
        assert_eq!(page.0[DATA + 4..DATA + 36], [0; 32]);
        assert_eq!(page.0[DATA + 36], 0xff);
    }

    fn response<'a>(
        id: &'a mut [u8; ID_LEN],
        serial: &[u8],
        status: u8,
        len: u32,
    ) -> Result<&'a str, IdError> {
        let mut page = Page([0; 4096]);
        let (mut queue, used) = submit(&mut page);
        page.0[DATA + 16..][..serial.len()].copy_from_slice(serial);
        page.0[DATA + 36] = status;
        page.0[used + 8..used + 12].copy_from_slice(&len.to_le_bytes());
        page.0[used + 2..used + 4].copy_from_slice(&1u16.to_le_bytes());
        let written = queue.poll().unwrap().unwrap();
        finish_get_id(&queue, written, id)
    }

    #[test]
    fn accepts_empty_terminated_and_full_width_ids() {
        let mut id = [0; ID_LEN];
        assert_eq!(response(&mut id, b"", 0, 21), Ok(""));
        assert_eq!(response(&mut id, b"root \0\xff", 0, 21), Ok("root "));
        let full = "12345678901234567890";
        assert_eq!(response(&mut id, full.as_bytes(), 0, 21), Ok(full));
    }

    #[test]
    fn rejects_failed_short_and_invalid_string_responses() {
        let mut id = [0; ID_LEN];
        for (status, len, error) in [
            (1, 21, IdError::Io),
            (2, 1, IdError::Unsupported),
            (0xff, 21, IdError::InvalidResponse),
            (0, 20, IdError::InvalidResponse),
        ] {
            assert_eq!(response(&mut id, b"stale", status, len), Err(error));
        }
        assert_eq!(
            response(&mut id, b"\xff", 0, 21),
            Err(IdError::InvalidResponse)
        );
    }

    #[test]
    fn writes_and_barriers_expose_only_the_status_byte_for_device_writes() {
        for (kind, sector, size) in [(1u32, 123u64, 528usize), (4, 0, 16)] {
            let mut page = Page([0; 4096]);
            let mut queue =
                unsafe { Queue::adopt(0, page.0.as_mut_ptr() as usize, PHYSICAL, 1) }.unwrap();
            let status = if kind == 1 {
                publish_write(&mut queue, sector, &[0xa5; 512]).unwrap()
            } else {
                publish_flush(&mut queue).unwrap()
            };
            assert_eq!(status, size);
            assert_eq!(page.0[DATA..DATA + 4], kind.to_le_bytes());
            assert_eq!(page.0[DATA + 8..DATA + 16], sector.to_le_bytes());
            assert!(
                page.0[DATA + 16..DATA + size]
                    .iter()
                    .all(|&byte| byte == 0xa5)
            );
            assert_eq!(page.0[DATA + size], 0xff);
            assert_eq!(page.0[8..12], (size as u32).to_le_bytes());
            assert_eq!(page.0[12..14], DESC_NEXT.to_le_bytes());
            assert_eq!(
                page.0[16..24],
                (PHYSICAL + (DATA + size) as u64).to_le_bytes()
            );
            assert_eq!(page.0[24..28], 1u32.to_le_bytes());
            assert_eq!(page.0[28..30], DESC_WRITE.to_le_bytes());
        }
    }

    #[test]
    fn read_request_places_status_after_all_data() {
        let mut page = Page([0; 4096]);
        let mut device = Transport::new(Registers::default()).unwrap();
        let mut queue =
            unsafe { Queue::attach(&mut device, 0, page.0.as_mut_ptr() as usize, PHYSICAL) }
                .unwrap();
        for invalid in [0, 513, 4096, usize::MAX & !511] {
            assert_eq!(
                publish_read(&mut queue, 7, invalid),
                Err(Error::InvalidBuffer)
            );
        }
        let status = submit_read(&mut device, &mut queue, 7, 3 * 512).unwrap();
        assert_eq!(status, 16 + 3 * 512);
        assert_eq!(page.0[DATA..DATA + 4], 0u32.to_le_bytes());
        assert_eq!(page.0[DATA + 8..DATA + 16], 7u64.to_le_bytes());
        assert_eq!(page.0[DATA + status], 0xff);
        assert_eq!(page.0[DATA + 16..DATA + 16 + 512], [0; 512]);
    }
}
