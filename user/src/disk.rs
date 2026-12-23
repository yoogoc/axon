use crate::devices::{Device, Devices, wait_irq};
use crate::{file_pager::FilePager, files::Files};
use alloc::string::String;
use axon_abi::Status;
use axon_vfsd::{BlockDevice, BlockError, SECTOR_SIZE};
use axon_virtio::{
    block::{self, IdError},
    dma::{Buffer, Queue},
    drivers::BLOCK_DEVICE_ID,
};

pub struct Disk {
    device: Device,
    queue: Queue,
    irq_port: axon_sys::OwnedHandle,
    sectors: u64,
}

impl Disk {
    pub fn open(devices: &mut Devices) -> Result<Self, Status> {
        const READ_ONLY: u64 = 1 << 5;
        Self::attach(devices, READ_ONLY, 1)
    }

    fn attach(devices: &mut Devices, required: u64, pages: usize) -> Result<Self, Status> {
        let mut device = devices.take(BLOCK_DEVICE_ID, required, 0)?;
        let irq_port = devices.irq_port(&device, 1)?;
        let queue = devices.queue_window(&mut device, 0, pages)?;
        let sectors = u64::from(device.0.config32(0)) | (u64::from(device.0.config32(4)) << 32);
        device.0.driver_ready().map_err(|_| Status::BAD_STATE)?;
        Ok(Self {
            device,
            queue,
            irq_port,
            sectors,
        })
    }

    /// Query the immutable serial before handing the root queue to ext4.
    pub fn get_id(&mut self) -> Result<String, Status> {
        block::submit_get_id(&mut self.device.0, &mut self.queue).map_err(|_| Status::BAD_STATE)?;
        let written = wait_irq(&mut self.queue, &mut self.device, &self.irq_port)?;
        block::finish_get_id(&self.queue, written, &mut [0; block::ID_LEN])
            .map(String::from)
            .map_err(|error| match error {
                IdError::Unsupported => Status::NOT_SUPPORTED,
                IdError::Io => Status::BAD_STATE,
                IdError::InvalidResponse => Status::PROTOCOL_MISMATCH,
            })
    }

    pub fn mount(
        self,
        scope: axon_abi::Handle,
        early: crate::files::EarlyRoot,
        mounts: axon_vfsd::mounts::MountPlan,
    ) -> Result<Files<Self, FilePager>, Status> {
        // Only the stable read-only root gets an LRU. JournalDisk uses raw I/O.
        let root = crate::files::mount_root(self).map_err(|e| {
            axon_rt::println!("vfsd: mount failed: {e:?}");
            Status::BAD_STATE
        })?;
        let mut fs = early
            .switch(root, mounts)
            .map_err(|_| Status::BAD_STATE)?
            .with_reader(FilePager::new(scope)?);
        let mut data = [0xff; 64];
        let n = fs.read_root_file("/etc/motd", 0, &mut data).map_err(|e| {
            axon_rt::println!("vfsd: motd read failed: {e:?}");
            Status::BAD_STATE
        })?;
        if &data[..n] != b"Welcome to Axon\n"
            || data[n..].iter().any(|&b| b != 0xff)
            || fs.reader.supplied != 1
        {
            return Err(Status::BAD_STATE);
        }
        axon_rt::println!(
            "vfsd: mounted dev.blk.0 on / (ext4, ro), /etc/motd verified via PageRequest"
        );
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
        let written = wait_irq(&mut self.queue, &mut self.device, &self.irq_port)
            .map_err(|_| BlockError::Io)?;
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
use axon_journald::volume::{self, Error, Sector};

/// Only this newtype can submit writes. The root disk stays read-only.
pub struct JournalDisk(Disk);
impl JournalDisk {
    pub fn open(
        devices: &mut Devices,
    ) -> Result<(volume::Volume<Self>, axon_realmd::patch::PatchLayers), Status> {
        const FLUSH: u64 = 1 << 9;
        let disk = Disk::attach(
            devices,
            FLUSH,
            axon_abi::bootstrap::DriverMemory::JOURNAL_PAGES,
        )?;
        axon_realmd::events::durable::open_and_recover(Self(disk)).map_err(|error| {
            axon_rt::println!("journald: cannot open volume: {error:?}");
            Status::BAD_STATE
        })
    }
    fn submit(&mut self, sector: u64, data: Option<&Sector>) -> Result<(), Error> {
        let disk = &mut self.0;
        if sector >= disk.sectors {
            return Err(Error::Invalid);
        }
        let mut header = [0; 16];
        header[0] = if data.is_some() { 1 } else { 4 }; // VIRTIO_BLK_T_OUT / FLUSH
        header[8..].copy_from_slice(&sector.to_le_bytes());
        disk.queue.write(0, &header).map_err(|_| Error::Io)?;
        let mut len = header.len();
        if let Some(data) = data {
            disk.queue.write(len, data).map_err(|_| Error::Io)?;
            len += data.len();
        }
        disk.queue.write(len, &[0xff]).map_err(|_| Error::Io)?;
        disk.queue
            .submit(
                &mut disk.device.0,
                &[
                    Buffer {
                        offset: 0,
                        len,
                        writable: false,
                    },
                    Buffer {
                        offset: len,
                        len: 1,
                        writable: true,
                    },
                ],
            )
            .map_err(|_| Error::Io)?;
        let written =
            wait_irq(&mut disk.queue, &mut disk.device, &disk.irq_port).map_err(|_| Error::Io)?;
        let mut status = [0xff];
        disk.queue.read(len, &mut status).map_err(|_| Error::Io)?;
        if written != 1 || status != [0] {
            return Err(Error::Io);
        }
        Ok(())
    }
}
impl volume::Device for JournalDisk {
    fn sectors(&self) -> u64 {
        self.0.sectors
    }
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error> {
        self.0.read_sectors(sector, out).map_err(|_| Error::Io)
    }
    fn read_many(&mut self, sector: u64, out: &mut [Sector]) -> Result<(), Error> {
        self.0
            .read_sectors(sector, out.as_flattened_mut())
            .map_err(|_| Error::Io)
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error> {
        self.submit(sector, Some(data))
    }
    fn flush(&mut self) -> Result<(), Error> {
        self.submit(0, None)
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
        let max = (self.queue.capacity() - 17) / SECTOR_SIZE * SECTOR_SIZE;
        for chunk in out.chunks_mut(max) {
            self.read_chunk(sector, chunk)?;
            sector += (chunk.len() / SECTOR_SIZE) as u64;
        }
        Ok(())
    }
}
