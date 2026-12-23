use axon_journald::volume::*;
use std::collections::BTreeMap;

// Allocate only written sectors; use real segment boundaries and real checksums.
#[derive(Default)]
struct Disk(BTreeMap<u64, Box<Sector>>, Vec<(u64, usize)>);
impl Device for Disk {
    fn sectors(&self) -> u64 {
        IMAGE_SECTORS
    }
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error> {
        *out = self.0.get(&sector).map_or([0; 512], |b| **b);
        Ok(())
    }
    fn read_many(&mut self, sector: u64, out: &mut [Sector]) -> Result<(), Error> {
        self.1.push((sector, out.len()));
        for (i, row) in out.iter_mut().enumerate() {
            self.read(sector + i as u64, row)?;
        }
        Ok(())
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error> {
        assert!(sector < IMAGE_SECTORS);
        self.0.insert(sector, Box::new(*data));
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

const ITEM: Record<'static> = Record {
    time: 43,
    scope: 1,
    realm: 1,
    kind: 4,
    payload: b"row",
};
const FIRST: u64 = IMAGE_SECTORS - 2 * (RECORDS_PER_FILE + 1);

fn before_boundary() -> Volume<Disk> {
    let mut v = Volume::create_segments(Disk::default()).unwrap();
    assert_eq!(RECORDS_PER_FILE, 131071);
    while v.count() + 256 < RECORDS_PER_FILE {
        v.append_batch(&[ITEM; 256]).unwrap();
    }
    while v.count() < RECORDS_PER_FILE - 1 {
        v.append(ITEM).unwrap();
    }
    v
}

#[test]
fn one_barrier_spans_two_real_64_mib_files() {
    let mut v = before_boundary();
    v.enqueue(1, ITEM).unwrap();
    let last = Record {
        payload: b"new segment",
        ..ITEM
    };
    assert_eq!(v.append(last), Ok(RECORDS_PER_FILE));
    let mut disk = v.into_device();
    let second = FIRST + RECORDS_PER_FILE + 1;
    assert_eq!(&disk.0[&second][..8], b"AXJNL002");
    assert_eq!(&disk.0[&(second - 1)][..4], b"AXE1");
    assert_eq!(&disk.0[&(second + 1)][..4], b"AXE1");
    let mut v = Volume::open(disk).unwrap();
    let mut seen = vec![];
    v.tail(2, |seq, r| {
        assert_eq!(r, if seq == RECORDS_PER_FILE { last } else { ITEM });
        seen.push(seq);
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, [RECORDS_PER_FILE - 1, RECORDS_PER_FILE]);
    let snapshot = v.count();
    v.append_batch(&[ITEM; 5]).unwrap();
    seen.clear();
    v.scan_until(RECORDS_PER_FILE - 3, snapshot, |seq, row| {
        seen.push(seq);
        assert_eq!(row, if seq == RECORDS_PER_FILE { last } else { ITEM });
        Ok(true)
    })
    .unwrap();
    assert_eq!(seen, (RECORDS_PER_FILE - 3..snapshot).collect::<Vec<_>>());
    v.scan(u64::MAX, |_, _| panic!()).unwrap();
    v.query(0, 0, None, |_, _| panic!()).unwrap();
    disk = v.into_device();
    assert!(
        disk.1
            .ends_with(&[(second - 3, 1), (second - 2, 2), (second + 1, 1)])
    );
    disk.0.get_mut(&second).unwrap()[508] ^= 1;
    assert!(matches!(Volume::open(disk), Err(Error::Corrupt)));
}

// Overlay only this transaction, sharing the checked 64 MiB history. Record
// every attempted write/flush, including the one that reports failure.
struct Interrupted<'a> {
    base: &'a mut Disk,
    changes: BTreeMap<u64, Sector>,
    attempts: Vec<Option<u64>>,
    fail: usize,
    tear: bool,
}

impl Device for Interrupted<'_> {
    fn sectors(&self) -> u64 {
        self.base.sectors()
    }
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error> {
        if let Some(row) = self.changes.get(&sector) {
            *out = *row;
            Ok(())
        } else {
            self.base.read(sector, out)
        }
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error> {
        self.attempts.push(Some(sector));
        if self.attempts.len() == self.fail {
            if self.tear {
                let mut old = [0; 512];
                self.read(sector, &mut old)?;
                old[..256].copy_from_slice(&data[..256]);
                self.changes.insert(sector, old);
            }
            return Err(Error::Io);
        }
        self.changes.insert(sector, *data);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error> {
        self.attempts.push(None);
        if self.attempts.len() == self.fail {
            Err(Error::Io)
        } else {
            Ok(())
        }
    }
}

#[test]
fn interrupted_rollover_never_publishes_only_one_side_or_retries() {
    let mut base = before_boundary().into_device();
    let second = FIRST + RECORDS_PER_FILE + 1;
    let expected = [Some(second - 1), Some(second + 1), None, Some(FIRST), None];
    for fail in 1..=expected.len() {
        for tear in [false, true] {
            if tear && expected[fail - 1].is_none() {
                continue;
            }
            let disk = Interrupted {
                base: &mut base,
                changes: BTreeMap::new(),
                attempts: Vec::new(),
                fail,
                tear,
            };
            let mut v = Volume::open(disk).unwrap();
            v.enqueue(1, ITEM).unwrap();
            let last = Record {
                kind: 3,
                payload: b"checkpoint",
                ..ITEM
            };
            assert_eq!(v.append(last), Err(Error::Io));
            assert_eq!(v.committed_count(), Err(Error::Uncertain));
            assert_eq!(v.flush(), Err(Error::Uncertain));
            assert_eq!(v.append(last), Err(Error::Uncertain));
            let disk = v.into_device();
            assert_eq!(disk.attempts, expected[..fail]);
            let cold = Volume::open(disk);
            match fail {
                1 if !tear => assert_eq!(cold.unwrap().count(), RECORDS_PER_FILE - 1),
                5 => {
                    // The final flush failed but the complete head reached media.
                    let mut v = cold.unwrap();
                    assert_eq!(v.count(), RECORDS_PER_FILE + 1);
                    v.tail(2, |seq, row| {
                        assert_eq!(row, if seq == RECORDS_PER_FILE { last } else { ITEM });
                        Ok(())
                    })
                    .unwrap();
                }
                _ => assert!(matches!(cold, Err(Error::Corrupt))),
            }
        }
    }
}

#[test]
fn sparse_queries_batch_only_after_the_first_miss_and_stop_at_the_match() {
    let mut v = Volume::create_segments(Disk::default()).unwrap();
    let mut rows = [ITEM; 96];
    rows[35].kind = 3;
    v.append_batch(&rows).unwrap();
    let mut disk = v.into_device();
    disk.1.clear();
    let mut v = Volume::open(disk).unwrap();
    // Each tail poll and limit-one hit should still need just one sector.
    v.scan(3, |seq, _| {
        assert_eq!(seq, 3);
        Ok(false)
    })
    .unwrap();
    let mut seen = Vec::new();
    v.query(2, 1, Some(3), |seq, row| {
        assert_eq!(row, rows[35]);
        seen.push(seq);
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, [35]);
    let disk = v.into_device();
    assert!(disk.1.ends_with(&[
        (FIRST + 4, 1),
        (FIRST + 3, 1),
        (FIRST + 4, 31),
        (FIRST + 35, 31)
    ]));
}

#[test]
fn recovery_folds_checked_batches_once_and_rejects_bad_rows() {
    let mut v = Volume::create_segments(Disk::default()).unwrap();
    v.append_batch(&[ITEM; 64]).unwrap();
    let mut d = v.into_device();
    d.1.clear();
    let (v, seen) = Volume::open_with(d, 0, |seen, row| {
        assert_eq!(row, ITEM);
        *seen += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, 64);
    let mut d = v.into_device();
    assert_eq!(
        &d.1[2..],
        &[
            (FIRST + 1, 31),
            (FIRST + 32, 31),
            (FIRST + 63, 2),
            (FIRST + 65, 1)
        ]
    );
    d.0.get_mut(&(FIRST + 12)).unwrap()[508] ^= 1;
    let mut count = 0;
    let result = Volume::open_with(d, (), |_, _| {
        count += 1;
        Ok(())
    });
    assert!(matches!(result, Err(Error::Corrupt)));
    assert_eq!(count, 11);
}

#[test]
fn corrupt_header_or_nonblank_future_data_is_never_overwritten() {
    let mut disk = Volume::create_segments(Disk::default())
        .unwrap()
        .into_device();
    disk.0.insert(FIRST + 2, Box::new([9; 512]));
    let mut v = Volume::open(disk).unwrap();
    assert_eq!(v.append_batch(&[ITEM; 2]), Err(Error::Corrupt));
    assert_eq!(v.count(), 0);
    assert_eq!(v.enqueue(2, ITEM), Err(Error::Uncertain));
    let mut v = Volume::open(v.into_device()).unwrap();
    assert_eq!(v.append(ITEM), Err(Error::Corrupt));
    let mut disk = v.into_device();
    assert!(!disk.0.contains_key(&(FIRST + 1)));
    assert_eq!(*disk.0[&(FIRST + 2)], [9; 512]);
    disk.0.get_mut(&FIRST).unwrap()[8] ^= 1;
    assert!(matches!(Volume::open(disk), Err(Error::Corrupt)));
    let mut disk = Volume::create_segments(Disk::default())
        .unwrap()
        .into_device();
    disk.0.insert(FIRST + 1, Box::new([1; 512]));
    assert!(matches!(Volume::open(disk), Err(Error::Corrupt)));
}
