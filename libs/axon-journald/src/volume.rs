//! Append-only journal over private vfsd files or a legacy boot disk. Each record
//! occupies a sector. A flush separates record publication from the committed
//! count. A partial sector or ambiguous commit requires offline recovery, never
//! automatic truncation or reformatting. Recovery uses one bounded read window.

mod storage;
use storage::Storage;
pub use storage::{IMAGE_SECTORS, RECORDS_PER_FILE};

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
    fn read_many(&mut self, sector: u64, out: &mut [Sector]) -> Result<(), Error> {
        let capacity = self.sectors();
        if sector > capacity || out.len() as u64 > capacity - sector {
            return Err(Error::Invalid);
        }
        for (i, buf) in out.iter_mut().enumerate() {
            self.read(sector + i as u64, buf)?;
        }
        Ok(())
    }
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

/// A page of encoded records at most. Deadlines use the host monotonic clock.
pub const BUFFER_SECTORS: usize = 8;
pub const FLUSH_NS: u64 = 100_000_000;

pub struct Volume<D> {
    device: Storage<D>,
    count: u64,
    retention: Option<u64>,
    uncertain: bool,
    pending: alloc::vec::Vec<Sector>,
    deadline: u64,
}

// Precompute the eight reflected CRC-32 steps for each possible low byte.
const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut value = i as u32;
        let mut bit = 0;
        while bit < 8 {
            value = (value >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(value & 1));
            bit += 1;
        }
        table[i] = value;
        i += 1;
    }
    table
};

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC_TABLE[(crc as u8 ^ byte) as usize];
    }
    !crc
}
#[test]
fn crc_matches_ieee_check_value() {
    assert_eq!(crc(b"123456789"), 0xcbf4_3926);
}

fn seal(bytes: &mut Sector) {
    let checksum = crc(&bytes[..CHECKSUM]);
    bytes[CHECKSUM..].copy_from_slice(&checksum.to_le_bytes());
}
fn header(count: u64, retention: Option<u64>) -> Sector {
    let mut sector = [0; 512];
    sector[..8].copy_from_slice(b"AXJNL001");
    sector[8..16].copy_from_slice(&count.to_le_bytes());
    sector[16..24].copy_from_slice(&SECTORS.to_le_bytes());
    sector[24..32].copy_from_slice(&retention.unwrap_or(0).to_le_bytes());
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
            device.write(0, &header(0, None))?;
            device.flush()?;
        }
        Self::open(device)
    }

    /// Provision only on a new zero-filled image. Never convert legacy disks.
    pub fn create_segments(device: D) -> Result<Self, Error> {
        Self::open(Storage::create(device)?)
    }

    /// Guest recovery validates metadata and committed records without writes.
    pub fn open(device: D) -> Result<Self, Error> {
        Self::open_with(device, (), |_, _| Ok(())).map(|(volume, ())| volume)
    }

    /// Fold validated records into private state in one pass. Do not perform
    /// external effects here: later records or the frontier may still be corrupt.
    pub fn open_with<T>(
        device: D,
        mut state: T,
        mut fold: impl FnMut(&mut T, Record<'_>) -> Result<(), Error>,
    ) -> Result<(Self, T), Error> {
        let (device, count, retention) = Storage::open(device, |row| fold(&mut state, row))?;
        let volume = Self {
            device,
            count,
            retention,
            uncertain: false,
            pending: alloc::vec::Vec::new(),
            deadline: 0,
        };
        Ok((volume, state))
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// Limit the visible history to the newest `records` committed entries.
    /// This is a logical retention boundary; physical segment reclamation is
    /// deliberately separate so readers never observe partially rewritten data.
    pub fn set_retention(&mut self, records: Option<u64>) -> Result<(), Error> {
        self.retention = records
            .filter(|&records| records != 0)
            .map(|records| records.min(self.device.capacity()));
        self.device.set_retention(self.retention)
    }

    pub fn retention(&self) -> Option<u64> {
        self.retention
    }

    pub fn first_visible(&self) -> u64 {
        self.retention
            .map_or(0, |records| self.count.saturating_sub(records))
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
    /// Detach without I/O. Call flush before a clean shutdown; uncommitted
    /// buffered records are intentionally absent on crash recovery.
    pub fn into_device(self) -> D {
        self.device.into_device()
    }

    /// Enqueue a non-durable record. A successful return is not a disk ACK.
    pub fn enqueue(&mut self, now: u64, record: Record<'_>) -> Result<(), Error> {
        self.enqueue_sequence(now, record).map(|_| ())
    }

    pub fn enqueue_sequence(&mut self, now: u64, record: Record<'_>) -> Result<u64, Error> {
        let seq = self.committed_count()? + self.pending.len() as u64;
        if seq >= self.device.capacity() {
            return Err(Error::Full);
        }
        if record.payload.len() > MAX_PAYLOAD {
            return Err(Error::Invalid);
        }
        if self.pending.is_empty() {
            self.deadline = now.saturating_add(FLUSH_NS);
        }
        self.pending.push(Self::encode(seq, &record));
        if self.pending.len() == BUFFER_SECTORS
            || seq + 1 == self.device.capacity()
            || now >= self.deadline
        {
            self.flush()?;
        }
        Ok(seq)
    }

    pub fn flush_due(&mut self, now: u64) -> Result<(), Error> {
        if !self.pending.is_empty() && now >= self.deadline {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), Error> {
        if !self.pending.is_empty() {
            self.commit(&[])?;
        }
        Ok(())
    }

    pub fn append(&mut self, record: Record<'_>) -> Result<u64, Error> {
        self.append_batch(core::slice::from_ref(&record))
    }

    /// Commit earlier buffered records and this nonempty batch in order.
    /// Return the first sequence of the supplied batch, not the buffered prefix.
    pub fn append_batch(&mut self, records: &[Record<'_>]) -> Result<u64, Error> {
        if records.is_empty() {
            return Err(Error::Invalid);
        }
        self.commit(records)
    }

    fn commit(&mut self, records: &[Record<'_>]) -> Result<u64, Error> {
        let first = self.committed_count()? + self.pending.len() as u64;
        if records.len() as u64 > self.device.capacity() - first {
            return Err(Error::Full);
        }
        if records.iter().any(|r| r.payload.len() > MAX_PAYLOAD) {
            return Err(Error::Invalid);
        }
        let end = first + records.len() as u64;
        // Fail closed even on a failed preflight: a timed-out device cannot
        // safely reuse its DMA buffer and a full pending page must not grow.
        self.uncertain = true;
        self.device.prepare(self.count, end)?;
        for (seq, sector) in (self.count..first).zip(&self.pending) {
            self.device.write(seq, sector)?;
        }
        for (seq, record) in (first..end).zip(records) {
            self.device.write(seq, &Self::encode(seq, record))?;
        }
        self.device.publish(end, self.retention)?;
        self.count = end;
        self.pending.clear();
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
            if limit == 0 {
                self.count
            } else {
                first.max(self.first_visible())
            },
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
        visit: impl FnMut(u64, Record<'_>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        self.scan_until(first.max(self.first_visible()), self.count, visit)
    }

    /// Bound read-ahead by the snapshot's exclusive end as well as the current commit.
    pub fn scan_until(
        &mut self,
        first: u64,
        end: u64,
        mut visit: impl FnMut(u64, Record<'_>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let first = first.max(self.first_visible());
        let end = self.committed_count()?.min(end);
        if first >= end {
            return Ok(());
        }
        // A tail poll or a limit-one hit needs no heap window or read-ahead.
        let mut sector = [0; 512];
        self.device.read(first, &mut sector)?;
        if !visit(first, decode(&sector, first)?)? {
            return Ok(());
        }
        self.device.scan_batches(first + 1, end, visit)
    }
    pub fn tail(
        &mut self,
        limit: u64,
        visit: impl FnMut(u64, Record<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.query(self.count.saturating_sub(limit), limit, None, visit)
    }
}
