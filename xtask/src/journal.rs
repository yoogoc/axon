//! Provision a separate journal for each storage profile. Server acceptance
//! uses create_new exclusively and never opens the interactive journal.
use axon_journald::volume::{Device, Error, SECTORS, Sector, Volume};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
};

struct Image(File);
impl Device for Image {
    fn sectors(&self) -> u64 {
        SECTORS
    }
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error> {
        self.0
            .seek(SeekFrom::Start(sector * 512))
            .map_err(|_| Error::Io)?;
        self.0.read_exact(out).map_err(|_| Error::Io)
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error> {
        self.0
            .seek(SeekFrom::Start(sector * 512))
            .map_err(|_| Error::Io)?;
        self.0.write_all(data).map_err(|_| Error::Io)
    }
    fn flush(&mut self) -> Result<(), Error> {
        self.0.sync_all().map_err(|_| Error::Io)
    }
}

pub fn provision(path: &str, fresh: bool) -> io::Result<()> {
    let result = match OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => {
            file.set_len(SECTORS * 512)?;
            Volume::open_or_create(Image(file))
        }
        Err(e) if !fresh && e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path)?;
            if !meta.is_file() || meta.len() != SECTORS * 512 {
                return Err(io::Error::other(format!("invalid journal file: {path}")));
            }
            Volume::open(Image(File::open(path)?))
        }
        Err(e) => return Err(e),
    };
    result
        .map(drop)
        .map_err(|e| io::Error::other(format!("journal {path}: {e:?}")))
}

/// Reopen the real guest disk after shutdown; every acknowledged publish must
/// occur exactly once, in order, with its original AXI body.
pub fn verify_full(path: &str) -> io::Result<()> {
    use axon_realmd::events::durable::decode_event;
    let mut volume = Volume::open(Image(File::open(path)?))
        .map_err(|e| io::Error::other(format!("bad guest journal: {e:?}")))?;
    if volume.count() != SECTORS - 1 {
        return Err(io::Error::other("wrong full volume length"));
    }
    volume
        .scan(0, |seq, record| {
            if seq < 2 {
                let log = axon_realmd::journal::decode_log(record)?;
                if log.target != ["vfsd", "realmd"][seq as usize] {
                    return Err(Error::Corrupt);
                }
                return Ok(true);
            }
            let event = decode_event(record)?;
            if event.realm != 0
                || event.name != "ash/fill"
                || event.payload.0 != [seq as u8]
                || record.scope == 0
                || record.time == 0
            {
                return Err(Error::Corrupt);
            }
            Ok(true)
        })
        .map_err(|e| io::Error::other(format!("guest append mismatch: {e:?}")))?;
    println!(
        "JOURNAL APPEND PASS: {} durable Bus commits, stable Scope and no acknowledgement or follow entry on full disk",
        volume.count() - 2
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_journald::volume::Record;
    #[test]
    fn reopen_and_preserve_corrupt_image() {
        let path = format!("test-journal-{}.tmp", std::process::id());
        provision(&path, true).unwrap();
        assert!(provision(&path, true).is_err());
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut v = Volume::open(Image(file)).unwrap();
        let entry = Record {
            time: 10,
            realm: 1,
            scope: 2,
            kind: 0,
            payload: b"test",
        };
        v.append(entry).unwrap();
        drop(v);
        provision(&path, false).unwrap();
        let mut v = Volume::open(Image(File::open(&path).unwrap())).unwrap();
        assert_eq!(v.count(), 1);
        v.tail(1, |_, record| {
            assert_eq!(record, entry);
            Ok(())
        })
        .unwrap();
        drop(v);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[512] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert!(provision(&path, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(path).unwrap();
    }
}
