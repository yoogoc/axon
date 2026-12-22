use crate::devices::{Device, Devices, wait};
use axon_abi::Status;
use axon_vfsd::{BlockDevice, BlockError, Ext4Fs, SECTOR_SIZE};
use axon_virtio::{
    dma::{Buffer, Queue},
    drivers::BLOCK_DEVICE_ID,
};

pub struct Disk {
    device: Device,
    queue: Queue,
    sectors: u64,
}

impl Disk {
    pub fn open(devices: &mut Devices) -> Result<Self, Status> {
        const READ_ONLY: u64 = 1 << 5;
        let mut device = devices.take(BLOCK_DEVICE_ID, 0, READ_ONLY)?;
        let queue = devices.queue(&mut device, 0)?;
        let sectors = u64::from(device.0.config32(0)) | (u64::from(device.0.config32(4)) << 32);
        device.0.driver_ready().map_err(|_| Status::BAD_STATE)?;
        Ok(Self {
            device,
            queue,
            sectors,
        })
    }

    pub fn mount(self) -> Result<Ext4Fs<Self>, Status> {
        let mut fs = Ext4Fs::mount(self).map_err(|e| {
            axon_rt::println!("vfsd: mount failed: {e:?}");
            Status::BAD_STATE
        })?;
        let mut data = [0; 64];
        let n = fs
            .read_file("/etc/motd", 0, &mut data)
            .map_err(|_| Status::NOT_FOUND)?;
        if &data[..n] != b"Welcome to Axon\n" {
            return Err(Status::BAD_STATE);
        }
        axon_rt::println!("vfsd: mounted dev.blk.0 on / (ext4, ro), /etc/motd verified");
        Ok(fs)
    }

    fn read_chunk(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let mut header = [0; 16]; // VIRTIO_BLK_T_IN, reserved, sector
        header[8..].copy_from_slice(&sector.to_le_bytes());
        let status = 16 + out.len();
        self.queue.write(0, &header).map_err(|_| BlockError::Io)?;
        self.queue
            .write(status, &[0xff])
            .map_err(|_| BlockError::Io)?;
        self.queue
            .submit(
                &mut self.device.0,
                &[
                    Buffer {
                        offset: 0,
                        len: 16,
                        writable: false,
                    },
                    Buffer {
                        offset: 16,
                        len: out.len(),
                        writable: true,
                    },
                    Buffer {
                        offset: status,
                        len: 1,
                        writable: true,
                    },
                ],
            )
            .map_err(|_| BlockError::Io)?;
        let written = wait(&mut self.queue).map_err(|_| BlockError::Io)?;
        let mut result = [0xff];
        self.queue
            .read(status, &mut result)
            .map_err(|_| BlockError::Io)?;
        if written != out.len() + 1 || result != [0] {
            return Err(BlockError::Io);
        }
        self.queue.read(16, out).map_err(|_| BlockError::Io)
    }
}
impl BlockDevice for Disk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn read_sectors(&mut self, mut sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if !out.len().is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::Unaligned);
        }
        let count = (out.len() / SECTOR_SIZE) as u64;
        if sector > self.sectors || count > self.sectors - sector {
            return Err(BlockError::OutOfBounds);
        }
        const MAX: usize = (axon_virtio::dma::CAPACITY - 17) / SECTOR_SIZE * SECTOR_SIZE;
        for chunk in out.chunks_mut(MAX) {
            self.read_chunk(sector, chunk)?;
            sector += (chunk.len() / SECTOR_SIZE) as u64;
        }
        Ok(())
    }
}
