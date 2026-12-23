//! A small append-only boot journal on a dedicated block device. Each record
//! occupies a sector. A flush separates record publication from the committed
//! count. A partial sector or ambiguous commit requires offline recovery, never
//! automatic truncation or reformatting. No heap allocation during recovery.

pub type Sector = [u8; 512];
pub const SECTORS: u64 = 256;
const CHECKSUM: usize = 508;
const BODY: usize = 40;
pub const MAX_PAYLOAD: usize = CHECKSUM - BODY;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Io,
    Corrupt,
    Full,
    Invalid,
    Uncertain,
}

pub trait Device {
    fn sectors(&self) -> u64;
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error>;
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error>;
    fn flush(&mut self) -> Result<(), Error>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record<'a> {
    pub time: u64,
    pub realm: u64,
    pub scope: u64,
    pub kind: u16,
    pub payload: &'a [u8],
}

pub struct Volume<D> {
    device: D,
    count: u64,
    uncertain: bool,
}

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}
fn seal(bytes: &mut Sector) {
    let checksum = crc(&bytes[..CHECKSUM]);
    bytes[CHECKSUM..].copy_from_slice(&checksum.to_le_bytes());
}
fn header(count: u64) -> Sector {
    let mut sector = [0; 512];
    sector[..8].copy_from_slice(b"AXJNL001");
    sector[8..16].copy_from_slice(&count.to_le_bytes());
    sector[16..24].copy_from_slice(&SECTORS.to_le_bytes());
    seal(&mut sector);
    sector
}
fn word(bytes: &Sector, at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}
fn decode(data: &Sector, seq: u64) -> Result<Record<'_>, Error> {
    let len = u16::from_le_bytes(data[6..8].try_into().unwrap()) as usize;
    if &data[..4] != b"AXE1"
        || word(data, 8) != seq
        || len > MAX_PAYLOAD
        || data[BODY + len..CHECKSUM].iter().any(|&b| b != 0)
        || data[CHECKSUM..] != crc(&data[..CHECKSUM]).to_le_bytes()
    {
        return Err(Error::Corrupt);
    }
    Ok(Record {
        time: word(data, 16),
        realm: word(data, 24),
        scope: word(data, 32),
        kind: u16::from_le_bytes(data[4..6].try_into().unwrap()),
        payload: &data[BODY..BODY + len],
    })
}

impl<D: Device> Volume<D> {
    /// Provisioning only: never format a nonblank device, even if sector 0 is blank.
    pub fn open_or_create(mut device: D) -> Result<Self, Error> {
        if device.sectors() != SECTORS {
            return Err(Error::Invalid);
        }
        let mut sector = [0; 512];
        device.read(0, &mut sector)?;
        if sector == [0; 512] {
            for i in 1..SECTORS {
                device.read(i, &mut sector)?;
                if sector != [0; 512] {
                    return Err(Error::Corrupt);
                }
            }
            device.write(0, &header(0))?;
            device.flush()?;
        }
        Self::open(device)
    }

    /// Guest recovery is read-only and validates the whole volume before replay.
    pub fn open(mut device: D) -> Result<Self, Error> {
        if device.sectors() != SECTORS {
            return Err(Error::Invalid);
        }
        let mut sector = [0; 512];
        device.read(0, &mut sector)?;
        let count = word(&sector, 8);
        if count >= SECTORS || sector != header(count) {
            return Err(Error::Corrupt);
        }
        for i in 1..SECTORS {
            device.read(i, &mut sector)?;
            if i <= count {
                decode(&sector, i - 1)?;
            } else if sector != [0; 512] {
                return Err(Error::Corrupt);
            }
        }
        Ok(Self {
            device,
            count,
            uncertain: false,
        })
    }

    pub fn count(&self) -> u64 {
        self.count
    }
    /// High-water mark for a reader. After an ambiguous commit even an empty
    /// range must not be mistaken for a healthy end of the journal.
    pub fn committed_count(&self) -> Result<u64, Error> {
        if self.uncertain {
            Err(Error::Uncertain)
        } else {
            Ok(self.count)
        }
    }
    pub fn into_device(self) -> D {
        self.device
    }

    pub fn append(&mut self, record: Record<'_>) -> Result<u64, Error> {
        self.append_batch(core::slice::from_ref(&record))
    }

    /// Commit a nonempty batch under one high-water mark and return its first
    /// sequence. Validate the entire batch before dirtying any sector.
    pub fn append_batch(&mut self, records: &[Record<'_>]) -> Result<u64, Error> {
        let first = self.committed_count()?;
        if records.len() as u64 > SECTORS - 1 - first {
            return Err(Error::Full);
        }
        if records.is_empty() || records.iter().any(|r| r.payload.len() > MAX_PAYLOAD) {
            return Err(Error::Invalid);
        }
        let end = first + records.len() as u64;
        self.uncertain = true;
        for (seq, record) in (first..end).zip(records) {
            self.device.write(seq + 1, &Self::encode(seq, record))?;
        }
        self.device.flush()?;
        self.device.write(0, &header(end))?;
        self.device.flush()?;
        self.count = end;
        self.uncertain = false;
        Ok(first)
    }

    fn encode(seq: u64, record: &Record<'_>) -> Sector {
        let mut sector = [0; 512];
        sector[..4].copy_from_slice(b"AXE1");
        sector[4..6].copy_from_slice(&record.kind.to_le_bytes());
        sector[6..8].copy_from_slice(&(record.payload.len() as u16).to_le_bytes());
        for (chunk, value) in sector[8..BODY].as_chunks_mut::<8>().0.iter_mut().zip([
            seq,
            record.time,
            record.realm,
            record.scope,
        ]) {
            chunk.copy_from_slice(&value.to_le_bytes());
        }
        sector[BODY..BODY + record.payload.len()].copy_from_slice(record.payload);
        seal(&mut sector);
        sector
    }

    pub fn query(
        &mut self,
        first: u64,
        limit: u64,
        kind: Option<u16>,
        mut visit: impl FnMut(u64, Record<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut left = limit;
        self.scan(
            if limit == 0 { self.count } else { first },
            |seq, record| {
                if kind.is_none_or(|k| k == record.kind) {
                    visit(seq, record)?;
                    left -= 1;
                }
                Ok(left != 0)
            },
        )
    }

    /// Visit records in sequence order until the visitor returns false. A
    /// filtered page need not read the rest of the device once it is full.
    pub fn scan(
        &mut self,
        first: u64,
        mut visit: impl FnMut(u64, Record<'_>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let end = self.committed_count()?;
        let mut sector = [0; 512];
        for seq in first..end {
            self.device.read(seq + 1, &mut sector)?;
            if !visit(seq, decode(&sector, seq)?)? {
                break;
            }
        }
        Ok(())
    }
    pub fn tail(
        &mut self,
        limit: u64,
        visit: impl FnMut(u64, Record<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.query(self.count.saturating_sub(limit), limit, None, visit)
    }
}
