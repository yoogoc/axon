use axon_journald::volume::*;
#[derive(Clone)]
struct Disk {
    data: Vec<Sector>,
    writes_left: usize,
}
impl Disk {
    fn blank() -> Self {
        Self {
            data: vec![[0; 512]; SECTORS as usize],
            writes_left: usize::MAX,
        }
    }
    fn step(&mut self) -> Result<(), Error> {
        self.writes_left = self.writes_left.checked_sub(1).ok_or(Error::Io)?;
        Ok(())
    }
}
impl Device for Disk {
    fn sectors(&self) -> u64 {
        self.data.len() as u64
    }
    fn read(&mut self, i: u64, out: &mut Sector) -> Result<(), Error> {
        *out = self.data[i as usize];
        Ok(())
    }
    fn write(&mut self, i: u64, bytes: &Sector) -> Result<(), Error> {
        self.step()?;
        self.data[i as usize] = *bytes;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error> {
        self.step()
    }
}
const ENTRY: Record<'static> = Record {
    time: u64::MAX,
    realm: 2,
    scope: 7,
    kind: 3,
    payload: b"patch",
};
#[test]
fn guest_never_formats_and_provisioning_checks_the_last_sector() {
    let mut d = Disk::blank();
    assert!(matches!(Volume::open(d.clone()), Err(Error::Corrupt)));
    d.data.last_mut().unwrap()[511] = 1;
    d.writes_left = 0;
    assert!(matches!(
        Volume::open_or_create(d.clone()),
        Err(Error::Corrupt)
    ));
    d.data.pop();
    assert!(matches!(Volume::open_or_create(d), Err(Error::Invalid)));
}
#[test]
fn reopen_query_limit_tail_and_corruption() {
    let mut v = Volume::open_or_create(Disk::blank()).unwrap();
    for i in 0..5 {
        assert_eq!(
            v.append(Record {
                kind: 3 + i % 2,
                ..ENTRY
            }),
            Ok(i.into())
        );
    }
    let mut v = Volume::open(v.into_device()).unwrap();
    let mut seen = vec![];
    v.query(1, 1, Some(3), |seq, r| {
        assert_eq!(r, ENTRY);
        seen.push(seq);
        Ok(())
    })
    .unwrap();
    v.tail(2, |seq, _| {
        seen.push(seq);
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, [2, 3, 4]);
    let disk = v.into_device();
    for (i, j) in [(0, 8), (1, 40), (2, 511), (3, 6), (4, 42), (5, 7)] {
        let mut d = disk.clone();
        d.data[i][j] ^= 1;
        assert!(matches!(Volume::open(d), Err(Error::Corrupt)));
    }
    let mut d = disk.clone();
    d.data[5].fill(0);
    assert!(matches!(Volume::open(d), Err(Error::Corrupt)));
    let mut d = disk;
    d.data.swap(1, 3);
    assert!(matches!(Volume::open(d), Err(Error::Corrupt)));
}
#[test]
fn ambiguous_flush_or_write_poison_the_writer_until_recovery() {
    for step in 0..4 {
        let mut d = Volume::open_or_create(Disk::blank()).unwrap().into_device();
        d.writes_left = step;
        let mut v = Volume::open(d).unwrap();
        assert_eq!(v.append(ENTRY), Err(Error::Io));
        assert_eq!(v.append(ENTRY), Err(Error::Uncertain));
        assert_eq!(v.tail(1, |_, _| Ok(())), Err(Error::Uncertain));
        let reopened = Volume::open(v.into_device());
        match step {
            0 => assert_eq!(reopened.unwrap().count(), 0),
            3 => assert_eq!(reopened.unwrap().count(), 1),
            _ => assert!(matches!(reopened, Err(Error::Corrupt))),
        }
    }
}
#[test]
fn batch_has_one_commit_boundary_and_validates_before_writing() {
    let mut v = Volume::open_or_create(Disk::blank()).unwrap();
    v.append(ENTRY).unwrap();
    let mut disk = v.into_device();
    // Two data writes, a data flush, one header and a final flush.
    disk.writes_left = 5;
    let mut v = Volume::open(disk).unwrap();
    let bad = Record {
        payload: &[0; MAX_PAYLOAD + 1],
        ..ENTRY
    };
    assert_eq!(v.append_batch(&[]), Err(Error::Invalid));
    assert_eq!(v.append_batch(&[ENTRY, bad]), Err(Error::Invalid));
    assert_eq!(
        v.append_batch(&[ENTRY; SECTORS as usize - 1]),
        Err(Error::Full)
    );
    let last = Record {
        payload: b"last",
        ..ENTRY
    };
    assert_eq!(v.append_batch(&[ENTRY, last]), Ok(1));
    let disk = v.into_device();
    assert_eq!(disk.writes_left, 0);
    let mut v = Volume::open(disk).unwrap();
    let mut rows = vec![];
    v.scan(0, |seq, r| {
        rows.push((seq, r.payload.to_vec()));
        Ok(true)
    })
    .unwrap();
    assert_eq!(
        rows,
        [
            (0, b"patch".to_vec()),
            (1, b"patch".to_vec()),
            (2, b"last".to_vec())
        ]
    );
}

#[test]
fn interrupted_batch_never_recovers_as_a_committed_prefix() {
    for step in 0..5 {
        let mut disk = Volume::open_or_create(Disk::blank()).unwrap().into_device();
        disk.writes_left = step;
        let mut v = Volume::open(disk).unwrap();
        assert_eq!(v.append_batch(&[ENTRY; 2]), Err(Error::Io));
        assert_eq!(v.committed_count(), Err(Error::Uncertain));
        assert_eq!(v.append(ENTRY), Err(Error::Uncertain));
        let cold = Volume::open(v.into_device());
        match step {
            0 => assert_eq!(cold.unwrap().count(), 0),
            4 => assert_eq!(cold.unwrap().count(), 2),
            _ => assert!(matches!(cold, Err(Error::Corrupt))),
        }
    }
}

#[test]
fn scans_stop_at_the_requested_match_and_propagate_visitor_errors() {
    let mut v = Volume::open_or_create(Disk::blank()).unwrap();
    for _ in 0..6 {
        v.append(ENTRY).unwrap();
    }
    let mut seen = vec![];
    v.scan(2, |seq, _| {
        seen.push(seq);
        Ok(seq != 3)
    })
    .unwrap();
    assert_eq!(seen, [2, 3]);
    assert_eq!(v.scan(0, |_, _| Err(Error::Invalid)), Err(Error::Invalid));
    v.query(0, 0, None, |_, _| panic!("empty query")).unwrap();
    v.scan(u64::MAX, |_, _| panic!("beyond end")).unwrap();
}

#[test]
fn full_log_cannot_overwrite_committed_records() {
    let mut v = Volume::open_or_create(Disk::blank()).unwrap();
    assert_eq!(
        v.append(Record {
            payload: &[0; MAX_PAYLOAD + 1],
            ..ENTRY
        }),
        Err(Error::Invalid)
    );
    for _ in 1..SECTORS {
        v.append(ENTRY).unwrap();
    }
    assert_eq!(v.append(ENTRY), Err(Error::Full));
    assert_eq!(Volume::open(v.into_device()).unwrap().count(), SECTORS - 1);
}
