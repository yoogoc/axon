//! Private FAT16 volume with two preallocated, contiguous 64 MiB files.
//! There is no directory mutation at runtime. Validate the complete geometry,
//! both FATs and all root entries before granting any file write. This is not
//! the general ESP driver; it never accepts an arbitrary FAT mount.
use crate::SECTOR_SIZE;

pub type Sector = [u8; SECTOR_SIZE];
pub const FILE_SECTORS: u64 = 64 * 1024 * 1024 / SECTOR_SIZE as u64;
const CLUSTER: u64 = 8;
const CLUSTERS: u64 = FILE_SECTORS / CLUSTER;
const FAT: u64 = (2 + 2 * CLUSTERS).div_ceil(256);
const ROOT: u64 = 1 + 2 * FAT;
const DATA: u64 = ROOT + 2;
pub const SECTORS: u64 = DATA + 2 * FILE_SECTORS;

pub trait Media {
    type Error;
    fn sectors(&self) -> u64;
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Self::Error>;
    /// Called with a range already bounded by the file and device geometry.
    fn read_many(&mut self, sector: u64, out: &mut [Sector]) -> Result<(), Self::Error> {
        for (i, buf) in out.iter_mut().enumerate() {
            self.read(sector + i as u64, buf)?;
        }
        Ok(())
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Self::Error>;
    fn sync(&mut self) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    Invalid,
    Io(E),
}

fn boot(out: &mut Sector) {
    out[..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
    out[3..11].copy_from_slice(b"AXON    ");
    out[11..13].copy_from_slice(&(SECTOR_SIZE as u16).to_le_bytes());
    out[13] = CLUSTER as u8;
    out[14] = 1; // reserved sectors
    out[16] = 2; // FAT copies
    out[17] = 32; // root entries
    out[21] = 0xf8;
    out[22..24].copy_from_slice(&(FAT as u16).to_le_bytes());
    out[24] = 63;
    out[26] = 255;
    out[32..36].copy_from_slice(&(SECTORS as u32).to_le_bytes());
    out[36] = 0x80;
    out[38] = 0x29;
    out[39..43].copy_from_slice(b"AX01");
    out[43..54].copy_from_slice(b"NO NAME    ");
    out[54..62].copy_from_slice(b"FAT16   ");
    out[62..64].copy_from_slice(&[0xeb, 0xfe]);
    out[510..].copy_from_slice(&[0x55, 0xaa]);
}

fn metadata(sector: u64) -> Sector {
    let mut out = [0; SECTOR_SIZE];
    if sector == 0 {
        boot(&mut out);
    } else if sector < ROOT {
        let first = (sector - 1) % FAT * 256;
        for (i, slot) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let cluster = first + i as u64;
            let next: u16 = match cluster {
                0 => 0xfff8,
                n if n > 2 * CLUSTERS + 1 => 0,
                n if (n - 1).is_multiple_of(CLUSTERS) => 0xffff,
                n => (n + 1) as u16,
            };
            slot.copy_from_slice(&next.to_le_bytes());
        }
    } else if sector == ROOT {
        for (i, name) in [b"00000000AXJ", b"00000001AXJ"].iter().enumerate() {
            let entry = &mut out[32 * i..][..32];
            entry[..11].copy_from_slice(*name);
            entry[11] = 0x20;
            let cluster = 2 + i as u64 * CLUSTERS;
            entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
            entry[28..32]
                .copy_from_slice(&((FILE_SECTORS * SECTOR_SIZE as u64) as u32).to_le_bytes());
        }
    }
    out
}

pub struct Files<D>(D);
impl<D: Media> Files<D> {
    /// Host provisioning only. Check the entire image before the first write.
    pub fn create(mut device: D) -> Result<Self, Error<D::Error>> {
        if device.sectors() != SECTORS {
            return Err(Error::Invalid);
        }
        let mut buf = [0; SECTOR_SIZE];
        for sector in 0..SECTORS {
            device.read(sector, &mut buf).map_err(Error::Io)?;
            if buf != [0; SECTOR_SIZE] {
                return Err(Error::Invalid);
            }
        }
        for sector in 0..DATA {
            device.write(sector, &metadata(sector)).map_err(Error::Io)?;
        }
        device.sync().map_err(Error::Io)?;
        Self::open(device)
    }

    pub fn open(mut device: D) -> Result<Self, Error<D::Error>> {
        if device.sectors() != SECTORS {
            return Err(Error::Invalid);
        }
        let mut buf = [0; SECTOR_SIZE];
        for sector in 0..DATA {
            device.read(sector, &mut buf).map_err(Error::Io)?;
            if buf != metadata(sector) {
                return Err(Error::Invalid);
            }
        }
        Ok(Self(device))
    }

    pub fn file(&mut self, index: u64) -> Result<File<'_, D>, Error<D::Error>> {
        if index >= 2 {
            return Err(Error::Invalid);
        }
        Ok(File {
            device: &mut self.0,
            start: DATA + index * FILE_SECTORS,
        })
    }
    pub fn sync(&mut self) -> Result<(), D::Error> {
        self.0.sync()
    }
    pub fn into_device(self) -> D {
        self.0
    }
}

pub struct File<'a, D> {
    device: &'a mut D,
    start: u64,
}
impl<D: Media> File<'_, D> {
    pub fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error<D::Error>> {
        self.read_many(sector, core::slice::from_mut(out))
    }
    pub fn read_many(&mut self, sector: u64, out: &mut [Sector]) -> Result<(), Error<D::Error>> {
        if sector >= FILE_SECTORS || out.len() as u64 > FILE_SECTORS - sector {
            return Err(Error::Invalid);
        }
        self.device
            .read_many(self.start + sector, out)
            .map_err(Error::Io)
    }
    pub fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error<D::Error>> {
        if sector >= FILE_SECTORS {
            return Err(Error::Invalid);
        }
        self.device
            .write(self.start + sector, data)
            .map_err(Error::Io)
    }
}
