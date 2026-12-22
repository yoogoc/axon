use super::*;
use axon_axi::Message;
use axon_journald::volume::{Device, Error, MAX_PAYLOAD, Record, SECTORS, Sector, Volume};
use axon_realmd::{
    events::durable::{DISK_ROOT, DURABLE_EVENT, VolumeJournal, decode_event, recover},
    patch::{APPLY, Action, REVERT, encode_patch},
};

struct Disk {
    data: Vec<Sector>,
    flushes: Rc<Cell<usize>>,
    fail_at: usize,
}
impl Device for Disk {
    fn sectors(&self) -> u64 {
        SECTORS
    }
    fn read(&mut self, sector: u64, out: &mut Sector) -> Result<(), Error> {
        *out = self.data[sector as usize];
        Ok(())
    }
    fn write(&mut self, sector: u64, data: &Sector) -> Result<(), Error> {
        self.data[sector as usize] = *data;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error> {
        self.flushes.set(self.flushes.get() + 1);
        if self.flushes.get() == self.fail_at {
            Err(Error::Io)
        } else {
            Ok(())
        }
    }
}
type SharedVolume = Rc<RefCell<Volume<Disk>>>;
fn volume(fail_at: usize) -> (SharedVolume, Rc<Cell<usize>>) {
    let flushes = Rc::new(Cell::new(0));
    let disk = Disk {
        data: vec![[0; 512]; SECTORS as usize],
        flushes: flushes.clone(),
        fail_at: usize::MAX,
    };
    let mut disk = Volume::open_or_create(disk).unwrap().into_device();
    disk.fail_at = fail_at;
    flushes.set(0);
    (Rc::new(RefCell::new(Volume::open(disk).unwrap())), flushes)
}
fn record(kind: u16, payload: &[u8]) -> Record<'_> {
    Record {
        time: 45,
        scope: 37,
        realm: DISK_ROOT,
        kind,
        payload,
    }
}
fn event() -> bus::Event {
    bus::Event {
        name: NAME.into(),
        realm: ROOT.as_u64(),
        durable: true,
        payload: Bytes(vec![0, 255, 1]),
    }
}

#[test]
fn both_flushes_are_required_before_fanout() {
    for fail in [1, 2, usize::MAX] {
        let (volume, flushes) = volume(fail);
        let sink = VolumeJournal::new(volume.clone(), 37, || Ok(45));
        let session = Broker::new(Loopback, sink).session(ROOT).unwrap();
        let trace = Rc::new(Trace::default());
        subscribe(&session, Target::new(&trace, None)).unwrap();
        let publish = || {
            let mut packet = request(Dispatch::Emit);
            packet.body.event = event();
            ready(session.publish(packet)).body
        };
        if fail <= 2 {
            assert_eq!(publish(), Err(BusError::Disconnected));
            assert_eq!(publish(), Err(BusError::Disconnected));
            assert_eq!(recover(&mut volume.borrow_mut()), Err(Error::Uncertain));
            assert!(trace.events.borrow().is_empty());
            assert_eq!(flushes.get(), fail);
        } else {
            assert_eq!(publish(), Ok(vec![]));
            assert_eq!(flushes.get(), 2);
            assert_eq!(trace.events.borrow().len(), 1);
            assert_eq!(volume.borrow().count(), 1);
        }
    }
}

#[test]
fn event_size_includes_axi_envelope_and_no_failed_append_consumes_space() {
    let (volume, flushes) = volume(usize::MAX);
    let sink = VolumeJournal::new(volume.clone(), 37, || Ok(45));
    let mut e = event();
    e.payload.0.resize(MAX_PAYLOAD, 0);
    assert_eq!(ready(sink.append(&e)), Err(BusError::Disconnected));
    e.realm = u64::MAX;
    e.payload.0.clear();
    assert_eq!(ready(sink.append(&e)), Err(BusError::Disconnected));
    e.realm = 0;
    let held = volume.borrow_mut();
    assert_eq!(ready(sink.append(&e)), Err(BusError::Disconnected));
    drop(held);
    assert_eq!(flushes.get(), 0);
    ready(sink.append(&e)).unwrap();
    assert_eq!(volume.borrow().count(), 1);
}

#[test]
fn mixed_reboot_preserves_patch_order_and_does_not_republish_history() {
    let (volume, flushes) = volume(usize::MAX);
    let bytes = encode_patch(99, &[Action::ReplaceNet]).unwrap();
    volume.borrow_mut().append(record(APPLY, &bytes)).unwrap();
    let sink = VolumeJournal::new(volume.clone(), 37, || Ok(45));
    for realm in [0, 1] {
        ready(sink.append(&bus::Event { realm, ..event() })).unwrap();
    }
    drop(sink);
    let disk = Rc::into_inner(volume).unwrap().into_inner().into_device();
    let mut v = Volume::open(disk).unwrap();
    assert_eq!(recover(&mut v).unwrap().effective().net, Some(99));
    v.query(1, 2, None, |seq, r| {
        let e = bus::Event {
            realm: seq - 1,
            ..event()
        };
        assert_eq!(decode_event(r)?, e);
        assert_eq!(
            r,
            Record {
                realm: seq,
                ..record(DURABLE_EVENT, &e.encode().unwrap())
            }
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(v.append(record(REVERT, &bytes)), Ok(3));
    let mut v = Volume::open(v.into_device()).unwrap();
    assert_eq!(recover(&mut v).unwrap().effective(), Default::default());
    assert_eq!((v.count(), flushes.get()), (4, 8));
}

#[test]
fn valid_sector_crc_does_not_authorize_bad_records() {
    let encoded = event().encode().unwrap();
    let invalid_name = bus::Event {
        name: "bad".into(),
        ..event()
    }
    .encode()
    .unwrap();
    let transient = bus::Event {
        durable: false,
        ..event()
    }
    .encode()
    .unwrap();
    let patch = encode_patch(99, &[Action::ReplaceNet]).unwrap();
    for bad in [
        record(2, &encoded),
        record(55, &encoded),
        record(DURABLE_EVENT, &encoded[..encoded.len() - 1]),
        record(DURABLE_EVENT, &invalid_name),
        record(DURABLE_EVENT, &transient),
        Record {
            realm: 2,
            ..record(DURABLE_EVENT, &encoded)
        },
        Record {
            realm: 0,
            ..record(APPLY, &patch)
        },
        record(REVERT, &patch),
    ] {
        let (v, _) = volume(usize::MAX);
        v.borrow_mut().append(bad).unwrap();
        assert_eq!(recover(&mut v.borrow_mut()), Err(Error::Corrupt));
    }
}
