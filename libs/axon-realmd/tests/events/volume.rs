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
    let (mut v, layers) = axon_realmd::events::durable::open_and_recover(disk).unwrap();
    assert_eq!(layers.effective().net, Some(99));
    assert_eq!(recover(&mut v).unwrap(), layers);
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

use axon_realmd::journal::{
    Reader,
    wire::{self, EventKind, Filter, JournalError, JournalServer, QueryRequest, Range},
};

fn query(first_seq: u64, limit: u32) -> QueryRequest {
    QueryRequest {
        filter: Filter {
            realm: None,
            scope: None,
            kind: None,
        },
        range: Range { first_seq, limit },
    }
}

#[test]
fn query_filters_before_counting_matches_and_cannot_expand_realm_authority() {
    let (volume, _) = volume(usize::MAX);
    let reader = Reader::new(volume.clone(), ROOT);
    let patch = encode_patch(4, &[Action::ReplaceNet]).unwrap();
    volume.borrow_mut().append(record(APPLY, &patch)).unwrap();
    let sink = VolumeJournal::new(volume.clone(), 51, || Ok(34));
    let mut tree = Realm::from_plan(&RealmPlan::build(&[]).unwrap());
    let child = tree.create_child_realm(ROOT, &[], PlanOnly).unwrap();
    ready(sink.append(&bus::Event {
        realm: child.as_u64(),
        ..event()
    }))
    .unwrap();
    ready(sink.append(&event())).unwrap();
    volume.borrow_mut().append(record(REVERT, &patch)).unwrap();
    let mut q = query(0, 1);
    q.filter.scope = Some(51);
    let rows = ready(reader.query(q.clone())).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq, 2);
    assert_eq!(rows[0].realm, 0);
    assert_eq!(rows[0].payload.0, event().encode().unwrap());
    let other = Reader::new(volume.clone(), child);
    assert_eq!(ready(other.query(q.clone())).unwrap()[0].seq, 1);
    q.filter.realm = Some(child.as_u64());
    assert_eq!(ready(reader.query(q)), Err(JournalError::PermissionDenied));
    let mut q = query(1, 1);
    q.filter.kind = Some(EventKind::PatchReverted);
    assert_eq!(ready(reader.query(q)).unwrap()[0].seq, 3);
    assert_eq!(
        ready(reader.query(query(0, 0))),
        Err(JournalError::OutOfRange)
    );
    assert_eq!(
        ready(reader.append(wire::AppendRequest {
            entry: rows[0].clone()
        })),
        Err(JournalError::PermissionDenied)
    );
    assert_eq!(volume.borrow().count(), 4);
}

#[test]
fn private_event_writer_stamps_metadata_and_cannot_write_other_record_kinds() {
    use axon_realmd::events::durable::append_request;
    let (v, flushes) = volume(usize::MAX);
    let writer = VolumeJournal::new(v.clone(), 37, || Ok(45)).writer(ROOT);
    let request = append_request(&event()).unwrap();
    let denied = Err(JournalError::PermissionDenied);
    for entry in [
        wire::Entry {
            realm: 1,
            ..request.entry.clone()
        },
        wire::Entry {
            time: 1,
            ..request.entry.clone()
        },
        wire::Entry {
            seq: 1,
            ..request.entry.clone()
        },
        wire::Entry {
            scope: 1,
            ..request.entry.clone()
        },
        wire::Entry {
            kind: EventKind::PatchApplied,
            ..request.entry.clone()
        },
        wire::Entry {
            kind: EventKind::Log,
            ..request.entry.clone()
        },
    ] {
        assert_eq!(ready(writer.append(wire::AppendRequest { entry })), denied);
    }
    for bad in [
        bus::Event {
            realm: 1,
            ..event()
        },
        bus::Event {
            durable: false,
            ..event()
        },
        bus::Event {
            name: "net/pre-connect".into(),
            ..event()
        },
        bus::Event {
            name: "patch/applied".into(),
            ..event()
        },
    ] {
        let mut forged = request.clone();
        forged.entry.payload = Bytes(bad.encode().unwrap());
        assert_eq!(ready(writer.append(forged)), denied);
    }
    assert_eq!(
        ready(writer.query(query(0, 1))),
        Err(JournalError::PermissionDenied)
    );
    assert_eq!(
        ready(writer.tail(wire::TailRequest { follow: true })),
        Err(JournalError::PermissionDenied)
    );
    assert_eq!(flushes.get(), 0);
    for seq in 0..2 {
        let response = ready(wire::dispatch(
            &writer,
            wire::PROTOCOL_ID as u32,
            0,
            &request.encode().unwrap(),
        ))
        .unwrap();
        assert_eq!(wire::AppendResponse::decode(&response).unwrap(), Ok(seq));
        assert_eq!(flushes.get(), (seq as usize + 1) * 2);
    }
    let rows = ready(Reader::new(v, ROOT).query(query(0, 3))).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[1],
        wire::Entry {
            time: 45,
            scope: 37,
            seq: 1,
            ..request.entry
        }
    );
}

#[test]
fn private_patch_writer_binds_one_exact_plan_and_stamps_the_commit() {
    use axon_realmd::{journal::PatchWriter, patch::PatchLayers};
    let (v, flushes) = volume(usize::MAX);
    let mut layers = PatchLayers::default();
    let bytes = encode_patch(11, &[Action::ReplaceNet]).unwrap();
    let change = layers.apply(&bytes).unwrap();
    let writer = || PatchWriter::new(&v, 37, || Ok(45), &change);
    let request = writer().request();
    let denied = Err(JournalError::PermissionDenied);
    let different = encode_patch(11, &[Action::SetFsCounter(true)]).unwrap();
    for entry in [
        wire::Entry {
            realm: 1,
            ..request.entry.clone()
        },
        wire::Entry {
            time: 1,
            ..request.entry.clone()
        },
        wire::Entry {
            scope: 37,
            ..request.entry.clone()
        },
        wire::Entry {
            seq: 1,
            ..request.entry.clone()
        },
        wire::Entry {
            kind: EventKind::PatchReverted,
            ..request.entry.clone()
        },
        wire::Entry {
            kind: EventKind::DurableEvent,
            ..request.entry.clone()
        },
        wire::Entry {
            kind: EventKind::Log,
            ..request.entry.clone()
        },
        wire::Entry {
            payload: Bytes(different.to_vec()),
            ..request.entry.clone()
        },
    ] {
        let w = writer();
        assert_eq!(ready(w.append(wire::AppendRequest { entry })), denied);
        assert_eq!(ready(w.append(request.clone())), denied);
        assert_eq!(w.committed_seq(), None);
    }
    let w = PatchWriter::new(&v, 0, || Ok(45), &change);
    assert_eq!(ready(w.append(request.clone())), denied);
    let w = writer();
    assert_eq!(
        ready(w.query(query(0, 1))),
        Err(JournalError::PermissionDenied)
    );
    assert_eq!(
        ready(w.tail(wire::TailRequest { follow: true })),
        Err(JournalError::PermissionDenied)
    );
    assert_eq!(flushes.get(), 0);
    // Losing the encoded reply must not invalidate the local durable decision.
    drop(
        ready(wire::dispatch(
            &w,
            wire::PROTOCOL_ID as u32,
            0,
            &request.encode().unwrap(),
        ))
        .unwrap(),
    );
    assert_eq!(w.committed_seq(), Some(0));
    assert_eq!(ready(w.append(request)), denied);
    assert_eq!(flushes.get(), 2);
    change.commit();
    assert_eq!(recover(&mut v.borrow_mut()).unwrap(), layers);
    let change = layers.revert(11).unwrap();
    let w = PatchWriter::new(&v, 37, || Ok(45), &change);
    assert_eq!(ready(w.append(w.request())), Ok(1));
    assert_eq!(w.committed_seq(), Some(1));
    change.commit();
    assert_eq!(flushes.get(), 4);
    v.borrow_mut()
        .tail(2, |seq, row| {
            assert_eq!(row, record(if seq == 0 { APPLY } else { REVERT }, &bytes));
            Ok(())
        })
        .unwrap();
    assert_eq!(recover(&mut v.borrow_mut()).unwrap(), layers);
}

#[test]
fn patch_reply_names_the_patch_not_the_buffered_log_and_revert_is_bound_to_original_ops() {
    use axon_logd::sink::wire::{Level, Record as Log};
    use axon_realmd::{
        journal::{LOG, PatchWriter, Progress},
        patch::PatchLayers,
    };
    let (v, flushes) = volume(usize::MAX);
    let log = Log {
        level: Level::Info,
        target: "net".into(),
        message: "online".into(),
        fields: Default::default(),
    }
    .encode()
    .unwrap();
    v.borrow_mut().enqueue(0, record(LOG, &log)).unwrap();
    let mut follow = Reader::new(v.clone(), ROOT).subscribe(true).unwrap();
    follow.start(query(0, 3).range).unwrap();
    assert_eq!(follow.poll(), Ok(Progress::Pending));
    let mut layers = PatchLayers::default();
    let bytes = encode_patch(14, &[Action::ReplaceNet]).unwrap();
    let change = layers.apply(&bytes).unwrap();
    let w = PatchWriter::new(&v, 37, || Ok(46), &change);
    let reply = ready(wire::dispatch(
        &w,
        wire::PROTOCOL_ID as u32,
        0,
        &w.request().encode().unwrap(),
    ))
    .unwrap();
    assert_eq!(wire::AppendResponse::decode(&reply).unwrap(), Ok(1));
    assert_eq!(w.committed_seq(), Some(1));
    change.commit();
    assert_eq!(flushes.get(), 2);
    let change = layers.revert(14).unwrap();
    let w = PatchWriter::new(&v, 37, || Ok(47), &change);
    let mut forged = w.request();
    forged.entry.payload = Bytes(
        encode_patch(14, &[Action::SetFsCounter(true)])
            .unwrap()
            .to_vec(),
    );
    assert_eq!(ready(w.append(forged)), Err(JournalError::PermissionDenied));
    assert_eq!(w.committed_seq(), None);
    assert_eq!(flushes.get(), 2);
    let rows = ready(Reader::new(v.clone(), ROOT).query(query(0, 3))).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].kind.clone(), &rows[0].payload.0),
        (EventKind::Log, &log)
    );
    assert_eq!(rows[1].kind, EventKind::PatchApplied);
    assert_eq!(rows[1].payload.0, bytes);
    for row in rows {
        assert_eq!(follow.poll(), Ok(Progress::Entry(row)));
    }
    assert_eq!(follow.poll(), Ok(Progress::Pending));
    drop(follow);
    let disk = Rc::into_inner(v).unwrap().into_inner().into_device();
    let (_, cold) = axon_realmd::events::durable::open_and_recover(disk).unwrap();
    assert_eq!(cold, layers);
    assert_eq!(cold.effective().net, Some(14));
}

#[test]
fn failed_patch_flush_never_sets_a_commit_witness_or_allows_retry() {
    use axon_realmd::{journal::PatchWriter, patch::PatchLayers};
    for fail in [1, 2] {
        let (v, flushes) = volume(fail);
        let mut layers = PatchLayers::default();
        let change = layers
            .apply(&encode_patch(12, &[Action::ReplaceNet]).unwrap())
            .unwrap();
        let w = PatchWriter::new(&v, 37, || Ok(45), &change);
        assert_eq!(ready(w.append(w.request())), Err(JournalError::Io));
        assert_eq!(w.committed_seq(), None);
        assert_eq!(
            ready(w.append(w.request())),
            Err(JournalError::PermissionDenied)
        );
        assert_eq!(flushes.get(), fail);
        assert_eq!(v.borrow().committed_count(), Err(Error::Uncertain));
        assert_eq!(layers.effective(), Default::default());
    }
}

#[test]
fn durable_ack_commits_prior_buffered_logs_in_order_without_extending_snapshots() {
    use axon_logd::sink::wire::{Level, Record as Log};
    use axon_realmd::{
        events::durable::append_request,
        journal::{LOG, Progress},
    };
    let (v, flushes) = volume(usize::MAX);
    let bytes = Log {
        level: Level::Info,
        target: "boot".into(),
        message: "ready".into(),
        fields: Default::default(),
    }
    .encode()
    .unwrap();
    v.borrow_mut().enqueue(0, record(LOG, &bytes)).unwrap();
    let subscribe = |follow| {
        let mut cursor = Reader::new(v.clone(), ROOT).subscribe(follow).unwrap();
        cursor.start(query(0, 2).range).unwrap();
        cursor
    };
    let mut snapshot = subscribe(false);
    let mut follower = subscribe(true);
    assert_eq!(follower.poll(), Ok(Progress::Pending));
    assert_eq!(flushes.get(), 0);
    let writer = VolumeJournal::new(v, 37, || Ok(56)).writer(ROOT);
    assert_eq!(
        ready(writer.append(append_request(&event()).unwrap())),
        Ok(1)
    );
    assert_eq!(flushes.get(), 2);
    assert_eq!(snapshot.poll(), Ok(Progress::Finished));
    assert!(
        matches!(follower.poll(), Ok(Progress::Entry(e)) if e.seq == 0 && e.kind == EventKind::Log && e.payload.0 == bytes)
    );
    assert!(
        matches!(follower.poll(), Ok(Progress::Entry(e)) if e.seq == 1 && e.kind == EventKind::DurableEvent)
    );
    assert_eq!(follower.poll(), Ok(Progress::Finished));
}

#[test]
fn snapshot_pins_the_open_boundary_and_follow_skips_other_realms() {
    use axon_realmd::journal::Progress::*;
    let (v, _) = volume(usize::MAX);
    let sink = VolumeJournal::new(v.clone(), 51, || Ok(34));
    let subscribe = |follow| Reader::new(v.clone(), ROOT).subscribe(follow).unwrap();
    ready(sink.append(&event())).unwrap();
    let mut snapshot = subscribe(false);
    let mut follower = subscribe(true);
    ready(sink.append(&event())).unwrap();
    let page = ready(Reader::new(v.clone(), ROOT).query(query(0, 2))).unwrap();
    assert_eq!(snapshot.poll(), Ok(Pending));
    assert_eq!(
        snapshot.start(query(0, 0).range),
        Err(JournalError::OutOfRange)
    );
    snapshot.start(query(0, 2).range).unwrap();
    assert_eq!(snapshot.poll(), Ok(Entry(page[0].clone())));
    assert_eq!(snapshot.poll(), Ok(Finished));
    follower.start(query(1, 2).range).unwrap();
    assert_eq!(
        follower.start(query(0, 1).range),
        Err(JournalError::OutOfRange)
    );
    assert_eq!(follower.poll(), Ok(Entry(page[1].clone())));
    assert_eq!(follower.poll(), Ok(Pending));
    ready(sink.append(&bus::Event {
        realm: 1,
        ..event()
    }))
    .unwrap();
    assert_eq!(follower.poll(), Ok(Pending));
    ready(sink.append(&event())).unwrap();
    assert!(
        matches!(follower.poll(), Ok(Entry(e)) if e.seq == 3 && e.realm == 0 && e.payload.0 == event().encode().unwrap())
    );
    assert_eq!(follower.poll(), Ok(Finished));
    assert_eq!(snapshot.poll(), Ok(Finished));
}

#[test]
fn ambiguous_commit_is_neither_follow_data_nor_eof() {
    let (v, _) = volume(2);
    let mut follower = Reader::new(v.clone(), ROOT).subscribe(true).unwrap();
    follower.start(query(0, 1).range).unwrap();
    let sink = VolumeJournal::new(v.clone(), 51, || Ok(34));
    assert!(ready(sink.append(&event())).is_err());
    assert_eq!(follower.poll(), Err(JournalError::Io));
    assert!(matches!(
        Reader::new(v, ROOT).subscribe(false),
        Err(JournalError::Io)
    ));
}

#[test]
fn query_pages_resume_without_loss_and_fit_dynamic_and_typed_clients() {
    use axon_axi::dynamic::{self, Part};
    let (volume, _) = volume(usize::MAX);
    let reader = Reader::new(volume.clone(), ROOT);
    let sink = VolumeJournal::new(volume.clone(), 51, || Ok(34));
    for i in 0..35 {
        let mut e = event();
        if i == 24 {
            e.payload.0.resize(416, 255);
        }
        ready(sink.append(&e)).unwrap();
    }
    let doc =
        axon_axi::parse_and_validate(include_str!("../../../../axi/axon.journal.axi")).unwrap();
    let mut first = 0;
    loop {
        let body = query(first, u32::MAX).encode().unwrap();
        let reply = ready(wire::dispatch(&reader, wire::PROTOCOL_ID as u32, 1, &body)).unwrap();
        assert!(reply.len() <= IPC_BUFFER_BYTES);
        dynamic::decode(&doc, "Journal", "query", Part::Return, &reply).unwrap();
        let page = wire::QueryResponse::decode(&reply).unwrap().unwrap();
        if page.is_empty() {
            break;
        }
        for entry in page {
            assert_eq!(entry.seq, first);
            first += 1;
        }
    }
    assert_eq!(first, 35);
}

#[test]
fn logs_survive_cold_recovery_without_replaying_outputs_or_changing_patch_order() {
    use axon_logd::sink::wire::{Level, Record as Log};
    use axon_realmd::journal::LOG;
    let (v, flushes) = volume(usize::MAX);
    let patch = encode_patch(4, &[Action::ReplaceNet]).unwrap();
    let log = Log {
        level: Level::Warn,
        target: "net".into(),
        message: "retry".into(),
        fields: [("iface".into(), "eth0".into())].into(),
    };
    let bytes = log.encode().unwrap();
    for r in [
        record(APPLY, &patch),
        record(LOG, &bytes),
        record(REVERT, &patch),
    ] {
        v.borrow_mut().append(r).unwrap();
    }
    let disk = Rc::into_inner(v).unwrap().into_inner().into_device();
    let mut cold = Volume::open(disk).unwrap();
    assert_eq!(recover(&mut cold).unwrap().effective(), Default::default());
    let reader = Reader::new(Rc::new(RefCell::new(cold)), ROOT);
    let mut q = query(0, 1);
    q.filter.kind = Some(EventKind::Log);
    let rows = ready(reader.query(q)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].seq, rows[0].scope), (1, 37));
    assert_eq!(rows[0].payload.0, bytes);
    assert_eq!(flushes.get(), 6);
    let bad = Log {
        target: "spoof\r".into(),
        ..log
    }
    .encode()
    .unwrap();
    for invalid in [
        record(LOG, &bad),
        record(LOG, &patch),
        Record {
            realm: 2,
            ..record(LOG, &bytes)
        },
        Record {
            scope: 0,
            ..record(LOG, &bytes)
        },
    ] {
        let (v, _) = volume(usize::MAX);
        v.borrow_mut().append(invalid).unwrap();
        assert_eq!(recover(&mut v.borrow_mut()), Err(Error::Corrupt));
    }
}

#[test]
fn cold_recovery_and_public_readers_enforce_the_durable_writer_boundary() {
    use axon_realmd::events::{durable::open_and_recover, system};
    let reject = |row: Record<'_>| {
        let (v, flushes) = volume(usize::MAX);
        v.borrow_mut().append(row).unwrap();
        let reader = Reader::new(v.clone(), ROOT);
        assert_eq!(ready(reader.query(query(0, 1))), Err(JournalError::Io));
        let mut tail = reader.subscribe(false).unwrap();
        tail.start(query(0, 1).range).unwrap();
        assert_eq!(tail.poll(), Err(JournalError::Io));
        drop(tail);
        assert_eq!(recover(&mut v.borrow_mut()), Err(Error::Corrupt));
        let disk = Rc::into_inner(v).unwrap().into_inner().into_device();
        assert!(matches!(open_and_recover(disk), Err(Error::Corrupt)));
        assert_eq!(flushes.get(), 2);
    };
    for &name in system::NAMES.iter().chain([&"net/pre-connect"]) {
        let event = bus::Event {
            name: name.into(),
            ..event()
        };
        reject(record(DURABLE_EVENT, &event.encode().unwrap()));
    }
    reject(Record {
        scope: 0,
        ..record(DURABLE_EVENT, &event().encode().unwrap())
    });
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
        let disk = Rc::into_inner(v).unwrap().into_inner().into_device();
        assert!(matches!(
            axon_realmd::events::durable::open_and_recover(disk),
            Err(Error::Corrupt)
        ));
    }
}
