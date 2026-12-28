use crate::devices::{BlockWorker, Devices};
use crate::{file_pager::FilePager, files::Files};
use alloc::rc::Rc;
use alloc::string::String;
use axon_abi::Status;
use axon_journald::volume::{self, Error, Sector};
use axon_vfsd::{BlockDevice, BlockError, FilesystemKind, SECTOR_SIZE, probe_filesystem};
use core::cell::RefCell;

pub struct Disk(Rc<RefCell<BlockWorker>>);

impl Disk {
    pub fn open(devices: &mut Devices, fs: &axon_boot::BootFs<'static>) -> Result<Self, Status> {
        BlockWorker::open(devices, fs).map(|worker| Self(Rc::new(RefCell::new(worker))))
    }

    pub fn worker(&self) -> Rc<RefCell<BlockWorker>> {
        self.0.clone()
    }

    pub fn get_id(&mut self) -> Result<String, Status> {
        self.0.borrow_mut().get_id()
    }

    pub fn mount(
        self,
        scope: axon_abi::Handle,
        early: crate::files::EarlyRoot,
        mounts: axon_vfsd::mounts::MountPlan,
    ) -> Result<Files<Self, FilePager>, Status> {
        let mut device = self;
        let kind = probe_filesystem(&mut device).map_err(|error| {
            axon_rt::println!("vfsd: filesystem probe failed: {error:?}");
            Status::BAD_STATE
        })?;
        mounts.validate_device_kind(kind).map_err(|error| {
            axon_rt::println!("vfsd: device/filesystem mount mismatch: {error:?}");
            match kind {
                FilesystemKind::Fat16 => Status::NOT_SUPPORTED,
                FilesystemKind::Ext4 => Status::BAD_STATE,
            }
        })?;
        let root = crate::files::mount_root(device).map_err(|e| {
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
}

pub struct JournalDisk(Disk);
impl JournalDisk {
    pub fn open(
        devices: &mut Devices,
        fs: &axon_boot::BootFs<'static>,
    ) -> Result<(volume::Volume<Self>, axon_realmd::patch::PatchLayers), Status> {
        let disk = Disk(Rc::new(RefCell::new(BlockWorker::journal(devices, fs)?)));
        axon_realmd::events::durable::open_and_recover(Self(disk)).map_err(|error| {
            axon_rt::println!("journald: cannot open volume: {error:?}");
            Status::BAD_STATE
        })
    }
}

impl volume::Device for JournalDisk {
    fn sectors(&self) -> u64 {
        self.0.0.borrow().sector_count()
    }
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error> {
        self.0
            .0
            .borrow_mut()
            .read_sectors(sector, out)
            .map_err(|_| Error::Io)
    }
    fn read_many(&mut self, sector: u64, out: &mut [Sector]) -> Result<(), Error> {
        let bytes = out.as_flattened_mut();
        let mut current = sector;
        for chunk in bytes.chunks_mut(crate::block_wire::MAX_READ) {
            self.0
                .0
                .borrow_mut()
                .read_sectors(current, chunk)
                .map_err(|_| Error::Io)?;
            current += (chunk.len() / SECTOR_SIZE) as u64;
        }
        Ok(())
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error> {
        if sector >= self.sectors() {
            return Err(Error::Invalid);
        }
        self.0
            .0
            .borrow_mut()
            .write_sector(sector, data)
            .map_err(|_| Error::Io)
    }
    fn flush(&mut self) -> Result<(), Error> {
        self.0.0.borrow_mut().flush().map_err(|_| Error::Io)
    }
}

impl BlockDevice for Disk {
    fn sector_count(&self) -> u64 {
        self.0.borrow().sector_count()
    }
    fn read_sectors(&mut self, mut sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if !out.len().is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::Unaligned);
        }
        let count = (out.len() / SECTOR_SIZE) as u64;
        if sector > self.sector_count() || count > self.sector_count() - sector {
            return Err(BlockError::OutOfBounds);
        }
        for chunk in out.chunks_mut(crate::block_wire::MAX_READ) {
            self.0
                .borrow_mut()
                .read_sectors(sector, chunk)
                .map_err(|_| BlockError::Io)?;
            sector += (chunk.len() / SECTOR_SIZE) as u64;
        }
        Ok(())
    }
}
