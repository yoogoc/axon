//! One global commit point, including batches crossing a file boundary. The
//! second segment has an immutable identity header, never a second commit head.
use super::{Device, Error, SECTORS, Sector, decode, header, seal, word};
use axon_vfsd::fixed_fat::{self as fat, Files};

pub const IMAGE_SECTORS: u64 = fat::SECTORS;
pub const RECORDS_PER_FILE: u64 = fat::FILE_SECTORS - 1;
const _: () = assert!(fat::FILE_SECTORS * 512 == crate::file_store::SEGMENT_SIZE as u64);

pub(super) struct Disk<D>(pub D);
impl<D: Device> fat::Media for Disk<D> {
    type Error = Error;
    fn sectors(&self) -> u64 {
        self.0.sectors()
    }
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error> {
        self.0.read(sector, out)
    }
    fn read_many(&mut self, sector: u64, out: &mut [Sector]) -> Result<(), Error> {
        self.0.read_many(sector, out)
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error> {
        self.0.write(sector, data)
    }
    fn sync(&mut self) -> Result<(), Error> {
        self.0.flush()
    }
}
fn error(e: fat::Error<Error>) -> Error {
    match e {
        fat::Error::Invalid => Error::Corrupt,
        fat::Error::Io(e) => e,
    }
}
fn segment(index: u64, count: u64) -> Sector {
    let mut bytes = [0; 512];
    bytes[..8].copy_from_slice(b"AXJNL002");
    bytes[8..16].copy_from_slice(&count.to_le_bytes());
    bytes[16..24].copy_from_slice(&index.to_le_bytes());
    bytes[24..32].copy_from_slice(&(index * RECORDS_PER_FILE).to_le_bytes());
    bytes[32..40].copy_from_slice(&fat::FILE_SECTORS.to_le_bytes());
    seal(&mut bytes);
    bytes
}

pub(super) enum Storage<D> {
    Boot(D),
    Segments(Files<Disk<D>>),
}
impl<D: Device> Storage<D> {
    pub fn create(device: D) -> Result<D, Error> {
        let mut files = Files::create(Disk(device)).map_err(error)?;
        for i in [1, 0] {
            files
                .file(i)
                .map_err(error)?
                .write(0, &segment(i, 0))
                .map_err(error)?;
        }
        files.sync()?;
        Ok(files.into_device().0)
    }
    pub fn open(
        mut device: D,
        mut visit: impl FnMut(super::Record<'_>) -> Result<(), Error>,
    ) -> Result<(Self, u64), Error> {
        let mut sector = [0; 512];
        let (mut store, count) = match device.sectors() {
            SECTORS => {
                device.read(0, &mut sector)?;
                let count = word(&sector, 8);
                if count >= SECTORS || sector != header(count) {
                    return Err(Error::Corrupt);
                }
                (Self::Boot(device), count)
            }
            IMAGE_SECTORS => {
                let mut files = Files::open(Disk(device)).map_err(error)?;
                files
                    .file(0)
                    .map_err(error)?
                    .read(0, &mut sector)
                    .map_err(error)?;
                let count = word(&sector, 8);
                if count > 2 * RECORDS_PER_FILE || sector != segment(0, count) {
                    return Err(Error::Corrupt);
                }
                files
                    .file(1)
                    .map_err(error)?
                    .read(0, &mut sector)
                    .map_err(error)?;
                if sector != segment(1, 0) {
                    return Err(Error::Corrupt);
                }
                (Self::Segments(files), count)
            }
            _ => return Err(Error::Invalid),
        };
        store.scan_batches(0, count, |_, row| {
            visit(row)?;
            Ok(true)
        })?;
        // The legacy volume checks the entire unused tail. For the large files
        // check the frontier now and preflight every new extent before writing.
        let end = match store {
            Self::Boot(_) => store.capacity(),
            Self::Segments(_) => (count + 1).min(store.capacity()),
        };
        store.blank(count, end)?;
        Ok((store, count))
    }
    pub fn scan_batches(
        &mut self,
        mut seq: u64,
        end: u64,
        mut visit: impl FnMut(u64, super::Record<'_>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        // The guest's four-page queue fits 31 sectors plus ring and request
        // metadata. Under heap pressure fall back to the single-sector path.
        let size = end.saturating_sub(seq).min(31) as usize;
        let mut window = alloc::vec::Vec::new();
        let mut single = [0; 512];
        let window = if size > 1 && window.try_reserve_exact(size).is_ok() {
            window.resize(size, [0; 512]);
            window.as_mut_slice()
        } else {
            core::slice::from_mut(&mut single)
        };
        while seq < end {
            let offset = seq % RECORDS_PER_FILE;
            let n = (end - seq)
                .min(RECORDS_PER_FILE - offset)
                .min(window.len() as u64);
            let rows = &mut window[..n as usize];
            match self {
                Self::Boot(d) => d.read_many(seq + 1, rows)?,
                Self::Segments(files) => files
                    .file(seq / RECORDS_PER_FILE)
                    .map_err(error)?
                    .read_many(offset + 1, rows)
                    .map_err(error)?,
            }
            for row in rows {
                if !visit(seq, decode(row, seq)?)? {
                    return Ok(());
                }
                seq += 1;
            }
        }
        Ok(())
    }
    pub fn capacity(&self) -> u64 {
        match self {
            Self::Boot(_) => SECTORS - 1,
            Self::Segments(_) => 2 * RECORDS_PER_FILE,
        }
    }
    pub fn into_device(self) -> D {
        match self {
            Self::Boot(d) => d,
            Self::Segments(files) => files.into_device().0,
        }
    }
    fn blank(&mut self, first: u64, end: u64) -> Result<(), Error> {
        let mut sector = [0; 512];
        for seq in first..end {
            self.read(seq, &mut sector)?;
            if sector != [0; 512] {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }
    pub fn prepare(&mut self, first: u64, end: u64) -> Result<(), Error> {
        if matches!(self, Self::Segments(_)) {
            // Keep the next recovery frontier blank even when corruption
            // lies immediately beyond this batch.
            self.blank(first, (end + 1).min(self.capacity()))?;
        }
        Ok(())
    }
    pub fn read(&mut self, seq: u64, out: &mut Sector) -> Result<(), Error> {
        match self {
            Self::Boot(d) => d.read(seq + 1, out),
            Self::Segments(files) => files
                .file(seq / RECORDS_PER_FILE)
                .map_err(error)?
                .read(seq % RECORDS_PER_FILE + 1, out)
                .map_err(error),
        }
    }
    pub fn write(&mut self, seq: u64, bytes: &Sector) -> Result<(), Error> {
        match self {
            Self::Boot(d) => d.write(seq + 1, bytes),
            Self::Segments(files) => files
                .file(seq / RECORDS_PER_FILE)
                .map_err(error)?
                .write(seq % RECORDS_PER_FILE + 1, bytes)
                .map_err(error),
        }
    }
    pub fn publish(&mut self, end: u64) -> Result<(), Error> {
        match self {
            Self::Boot(d) => {
                d.flush()?;
                d.write(0, &header(end))?;
                d.flush()
            }
            Self::Segments(files) => {
                files.sync()?;
                files
                    .file(0)
                    .map_err(error)?
                    .write(0, &segment(0, end))
                    .map_err(error)?;
                files.sync()
            }
        }
    }
}
