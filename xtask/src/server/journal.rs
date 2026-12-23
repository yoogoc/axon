//! Cross-check actual Channel entries against the persisted AXI query view.
use super::{Result, Terminal};
use axon_axi::{
    Message,
    dynamic::{Codec, Part},
};
use axon_realmd::journal::wire::{Entry, QueryResponse};

const SNAPSHOT: &str = r#"call journal tail {"follow":false}"#;
const FOLLOW: &str = r#"call journal tail {"follow":true}"#;
const GRANT: &str = r#"{"Ok":0}"#;

// Expected commit positions in the shared Server disk, including the four
// supervised counter exceptions before the first patch. Overrides add none.
pub(super) const BOOT: u64 = 4;
pub(super) const FIRST_PATCH: u64 = BOOT * 2 + 4;
pub(super) const BOTH: u64 = FIRST_PATCH + 3;
pub(super) const COUNTER: u64 = BOTH + BOOT + 1;
pub(super) const DRIVER_LOG: u64 = COUNTER + BOOT + 1;
pub(super) const APPROVE: u64 = DRIVER_LOG + 1;
pub(super) const REVERT: u64 = APPROVE + BOOT + 1;
pub(super) const FINAL: u64 = REVERT + BOOT + 1;

pub(super) fn exceptions(term: &mut Terminal, live: bool) -> Result<()> {
    use axon_realmd::journal::wire::EventKind;
    let schema = axon_axi::parse_and_validate(include_str!("../../../axi/axon.log.axi"))
        .map_err(|_| "invalid log schema")?;
    let codec = Codec::for_type(&schema, &[], "Record").map_err(|_| "invalid log type")?;
    let deadline = std::time::Instant::now() + super::TIMEOUT;
    let rows = loop {
        let rows = range(term, 2 * BOOT, if live { 5 } else { 4 })?;
        if rows.len() == 4 {
            break rows;
        }
        if !live || rows.len() > 4 || std::time::Instant::now() >= deadline {
            return Err(format!("unexpected supervised fault logs: {rows:?}").into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    for (i, entry) in rows.iter().enumerate() {
        let seq = i + 2;
        let expected = codec.encode(&format!(r#"{{"level":"Warn","target":"kernel","message":"supervised EL0 exception: Breakpoint","fields":{{"seq":"{seq}"}}}}"#)).map_err(|_| "bad exception schema")?;
        if entry.kind != EventKind::Log
            || entry.payload.0 != expected
            || entry.scope != rows[0].scope
            || (i > 0 && entry.time <= rows[i - 1].time)
        {
            return Err(format!("invalid supervised fault at {}", entry.seq).into());
        }
    }
    println!("DEBUGLOG PASS: four supervised exceptions in order, live={live}");
    Ok(())
}

/// The dynamic AXI budget counts every payload byte, so even a short range
/// can span several pages. Never silently accept the first page as the range.
pub(super) fn range(term: &mut Terminal, first: u64, limit: usize) -> Result<Vec<Entry>> {
    let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.journal.axi"))
        .map_err(|_| "bad journal schema")?;
    let codec =
        Codec::new(&doc, &[], "Journal", "query", Part::Return).map_err(|_| "bad query schema")?;
    let mut rows = Vec::new();
    while rows.len() < limit {
        let seq = first + rows.len() as u64;
        let remaining = limit - rows.len();
        let page = term.command(&format!(r#"call journal query {{"filter":{{"realm":0,"scope":null,"kind":null}},"range":{{"first_seq":{seq},"limit":{remaining}}}}}"#))?;
        let bytes = codec
            .encode(&page)
            .map_err(|_| format!("bad query JSON: {page}"))?;
        let entries = QueryResponse::decode(&bytes)
            .map_err(|_| "bad query bytes")?
            .map_err(|_| "query rejected")?;
        if entries.is_empty() {
            break;
        }
        if entries.len() > remaining
            || entries.iter().enumerate().any(|(i, e)| {
                e.seq != seq + i as u64 || e.realm != 0 || e.scope == 0 || e.time == 0
            })
        {
            return Err(format!("wrong journal metadata: {page}").into());
        }
        rows.extend(entries);
    }
    Ok(rows)
}

pub(super) fn backfill(term: &mut Terminal, boot: &str, first: u64, services: usize) -> Result<()> {
    use axon_realmd::journal::wire::EventKind;
    let (early, mounted) = boot
        .split_once("vfsd: mounted dev.blk.0")
        .ok_or("missing mount")?;
    let (_, after) = mounted
        .split_once(&format!("journald: replayed {first} records"))
        .ok_or("wrong pre-backfill count")?;
    if !after.contains("journald: backfilled 4 early logs, lost=0") {
        return Err("missing ordered backfill".into());
    }
    let rows = range(term, first, 5)?;
    if rows.len() != 4
        || rows
            .windows(2)
            .any(|p| p[0].time > p[1].time || p[0].scope != p[1].scope)
    {
        return Err(format!("wrong boot log metadata at {first}: {rows:?}").into());
    }
    let diagnostic = |prefix: &str| {
        early
            .lines()
            .filter_map(|s| s.strip_prefix("[INFO ] "))
            .find(|s| s.starts_with(prefix))
            .ok_or("missing original kernel diagnostic")
    };
    let timer = diagnostic("timer: frequency=")?;
    let shared = diagnostic("init: ")?;
    if !timer.contains(" Hz, tick=") || !shared.ends_with(" immutable ELF pages shared with bootfs")
    {
        return Err("unexpected kernel diagnostics".into());
    }
    let log = axon_axi::parse_and_validate(include_str!("../../../axi/axon.log.axi"))
        .map_err(|_| "bad log schema")?;
    let codec = Codec::for_type(&log, &[], "Record").map_err(|_| "bad log record schema")?;
    let plan = format!("AXI profile planned {services} services");
    for (entry, (target, message, fields)) in rows.iter().zip([
        ("kernel", timer, r#"{"seq":"0"}"#),
        ("kernel", shared, r#"{"seq":"1"}"#),
        ("vfsd", "loaded /profile from early tmpfs root", "{}"),
        ("realmd", plan.as_str(), "{}"),
    ]) {
        let expected = codec
            .encode(&format!(
                r#"{{"level":"Info","target":"{target}","message":"{message}","fields":{fields}}}"#
            ))
            .map_err(|_| "bad expected log bytes")?;
        let stamp = format!("{target}: {message} time={}", entry.time);
        if entry.kind != EventKind::Log
            || entry.payload.0 != expected
            || !early.lines().any(|line| line.ends_with(&stamp))
        {
            return Err(format!("unmatched pre-mount record {stamp} at {}", entry.seq).into());
        }
    }
    println!(
        "BOOT LOG PASS: kernel and service AXI records at {first}, original timestamps and Scope"
    );
    Ok(())
}

pub(super) fn deny_direct_append(term: &mut Terminal) -> Result<()> {
    use axon_realmd::events::{bus::Event, durable::append_request};
    let event = Event {
        name: "ash/checkpoint".into(),
        realm: 0,
        durable: true,
        payload: axon_axi::message::Bytes(vec![0, 255, 1]),
    };
    let request = append_request(&event).map_err(|_| "invalid append request")?;
    let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.journal.axi"))
        .map_err(|_| "bad journal schema")?;
    let args = Codec::new(&doc, &[], "Journal", "append", Part::Arguments)
        .map_err(|_| "bad append schema")?
        .decode(&request.encode().map_err(|_| "bad append wire body")?)
        .map_err(|_| "bad append JSON")?;
    term.check(
        &format!("call journal append {args}"),
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.check("journal next", "pending")
}

// The Minimal disk is disposable and independent of the Server replay sequence.
pub(super) fn fill(term: &mut Terminal) -> Result<()> {
    let capacity = axon_journald::volume::SECTORS - 1;
    let publish = |i| {
        format!(
            r#"call events publish {{"event":{{"name":"ash/fill","realm":0,"payload":[{i}],"durable":true}},"mode":"Emit"}}"#
        )
    };
    let mut warm = None;
    for seq in BOOT..capacity {
        term.check(&publish(seq), r#"{"Ok":[]}"#)?;
        if seq == 127 || seq == capacity - 1 {
            let after = term.command("realm scope")?;
            if !after.starts_with("children=")
                || warm.get_or_insert_with(|| after.clone()) != &after
            {
                return Err(format!("append Scope drift: {warm:?} -> {after}").into());
            }
        }
    }
    term.check(FOLLOW, GRANT)?;
    term.check(
        &format!(r#"journal range {{"first_seq":{capacity},"limit":1}}"#),
        "submitted",
    )?;
    for _ in 0..2 {
        term.check(&publish(capacity), r#"{"Err":"Disconnected"}"#)?;
        term.check("journal next", "pending")?;
    }
    term.check("journal close", "closed")
}

fn submit(term: &mut Terminal, first: u64, limit: u64) -> Result<()> {
    term.check(
        &format!(r#"journal range {{"first_seq":{first},"limit":{limit}}}"#),
        "submitted",
    )
}

pub(super) fn follow(term: &mut Terminal) -> Result<()> {
    term.check(FOLLOW, GRANT)?;
    term.check(SNAPSHOT, r#"{"Err":"OutOfRange"}"#)?;
    term.check(
        r#"journal range {"first_seq":0,"limit":0}"#,
        "journal: Status(-1)",
    )?;
    submit(term, FIRST_PATCH, 3)?;
    term.check("journal next", "pending")
}

pub(super) fn follow_log(term: &mut Terminal, sequence: u64) -> Result<()> {
    term.check(FOLLOW, GRANT)?;
    submit(term, sequence, 1)?;
    term.check("journal next", "pending")
}

pub(super) fn wait_log(term: &mut Terminal, sequence: u64) -> Result<()> {
    // No query, durable write or shutdown may force the batch out here.
    let deadline = std::time::Instant::now() + super::TIMEOUT;
    loop {
        let row = term.command("journal next")?;
        if row != "pending" {
            compare(term, sequence, row)?;
            term.check("journal next", "eof")?;
            println!("LOG FLUSH PASS: follow delivered the timed batch before any storage barrier");
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err("unflushed journal log".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub(super) fn next(term: &mut Terminal, seq: u64) -> Result<()> {
    let row = term.command("journal next")?;
    compare(term, seq, row)
}

fn compare(term: &mut Terminal, seq: u64, row: String) -> Result<()> {
    let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.journal.axi"))
        .map_err(|_| "bad journal schema")?;
    let bytes = Codec::for_type(&doc, &[], "Entry")
        .map_err(|_| "bad Entry schema")?
        .encode(&row)
        .map_err(|_| format!("bad Channel entry: {row}"))?;
    let entry = Entry::decode(&bytes).map_err(|_| "invalid Entry bytes")?;
    let page = term.command(&format!(r#"call journal query {{"filter":{{"realm":0,"scope":null,"kind":null}},"range":{{"first_seq":{seq},"limit":1}}}}"#))?;
    let bytes = Codec::new(&doc, &[], "Journal", "query", Part::Return)
        .map_err(|_| "bad query schema")?
        .encode(&page)
        .map_err(|_| format!("bad query page: {page}"))?;
    let expected = QueryResponse::decode(&bytes)
        .map_err(|_| "invalid query response")?
        .map_err(|_| "query rejected")?;
    if entry.seq != seq || entry.realm != 0 || entry.scope == 0 || expected != [entry] {
        return Err(format!("tail/query mismatch at {seq}: {row} vs {page}").into());
    }
    Ok(())
}

pub(super) fn sparse_checkpoint(term: &mut Terminal, expected: &Entry) -> Result<()> {
    let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.journal.axi"))
        .map_err(|_| "bad journal schema")?;
    let codec =
        Codec::new(&doc, &[], "Journal", "query", Part::Return).map_err(|_| "bad query schema")?;
    let start = std::time::Instant::now();
    let page = term.command(r#"call journal query {"filter":{"realm":0,"scope":null,"kind":"DurableEvent"},"range":{"first_seq":0,"limit":2}}"#)?;
    let bytes = codec
        .encode(&page)
        .map_err(|_| format!("bad sparse page: {page}"))?;
    let rows = QueryResponse::decode(&bytes)
        .map_err(|_| "bad sparse reply")?
        .map_err(|_| "sparse query rejected")?;
    if rows != core::slice::from_ref(expected) {
        return Err(format!("filtered checkpoint mismatch: {rows:?}").into());
    }
    println!(
        "SPARSE PASS: only checkpoint at seq={} from seq=0 in {:?}",
        expected.seq,
        start.elapsed()
    );
    Ok(())
}

pub(super) fn boundary(term: &mut Terminal, first: u64) -> Result<()> {
    term.check(SNAPSHOT, GRANT)?;
    let count = 2 * BOOT + 1;
    submit(term, first, count + 1)?;
    for seq in first..first + count {
        next(term, seq)?;
    }
    term.check("journal next", "eof")
}

pub(super) fn patch_cycles(term: &mut Terminal, first: u64) -> Result<()> {
    use axon_realmd::{
        journal::wire::EventKind,
        patch::{Action, encode_patch},
    };
    let expected = encode_patch(1, &[Action::SetFsCounter(true)]).unwrap();
    let mut baseline = None;
    for _ in 0..4 {
        term.check("patch apply /etc/counter.ap1", "patch committed id=1")?;
        term.check("call fs sync {}", r#"{"Ok":null}"#)?;
        term.check("realm counter status", "on calls=1 ")?;
        term.check("patch revert 1", "patch committed id=1")?;
        term.check("realm counter status", "fs counter off")?;
        let after = term.command("realm scope")?;
        if !after.starts_with("children=")
            || baseline.get_or_insert_with(|| after.clone()) != &after
        {
            return Err(format!("patch cycle Scope drift: {baseline:?} -> {after}").into());
        }
    }
    let states: Vec<_> = (1..=4)
        .flat_map(|generation| {
            [
                super::counter_event(generation, "Active"),
                super::counter_event(generation, "Disposed"),
            ]
        })
        .collect();
    super::check_counter_events(term, &states)?;
    let rows = range(term, first, 9)?;
    if rows.len() != 8
        || rows.iter().enumerate().any(|(i, e)| {
            let kind = if i % 2 == 0 {
                EventKind::PatchApplied
            } else {
                EventKind::PatchReverted
            };
            e.kind != kind || e.payload.0 != expected || e.scope != rows[0].scope
        })
    {
        return Err(format!("wrong patch transaction history: {rows:?}").into());
    }
    println!("PATCH CYCLES PASS: four apply/revert pairs, exact AP1 journal and stable Scope");
    Ok(())
}

pub(super) fn reject_full_patch(term: &mut Terminal, capacity: u64) -> Result<()> {
    term.check(FOLLOW, GRANT)?;
    submit(term, capacity, 1)?;
    let mut baseline = None;
    for _ in 0..3 {
        term.check("patch apply /etc/counter.ap1", "patch: apply failed")?;
        term.check("patch ls", "active=[] fs_counter=false net=None")?;
        term.check("realm counter status", "fs counter off")?;
        term.check("call fs sync {}", r#"{"Ok":null}"#)?;
        term.check("journal next", "pending")?;
        let after = term.command("realm scope")?;
        if !after.starts_with("children=")
            || baseline.get_or_insert_with(|| after.clone()) != &after
        {
            return Err(format!("failed patch Scope drift: {baseline:?} -> {after}").into());
        }
    }
    term.check("journal close", "closed")?;
    super::check_counter_events(term, &[])?;
    if !term.command("events patch/applied")?.is_empty() {
        return Err("failed patch notified a subscriber".into());
    }
    // A rolled-back process must not advance the first visible generation.
    let before = term.command("realm scope")?;
    term.check(
        "realm counter on",
        "fs counter on calls=0 generation=1 restarts=0",
    )?;
    term.check("call fs sync {}", r#"{"Ok":null}"#)?;
    term.check("realm counter status", "on calls=1 generation=1 restarts=0")?;
    term.check("realm counter off", "fs counter off")?;
    super::check_counter_events(
        term,
        &[
            super::counter_event(1, "Active"),
            super::counter_event(1, "Disposed"),
        ],
    )?;
    if term.command("realm scope")? != before {
        return Err("post-abort counter Scope drift".into());
    }
    println!(
        "PATCH ABORT PASS: full journal preserved generation 1, no spurious callbacks, follow entry or Scope drift"
    );
    Ok(())
}

pub(super) fn freeze(term: &mut Terminal) -> Result<()> {
    term.check(SNAPSHOT, GRANT)
}

pub(super) fn drain_frozen(term: &mut Terminal) -> Result<()> {
    // The revert committed after open must not enter the snapshot.
    submit(term, 0, COUNTER + 2)?;
    for seq in 0..COUNTER - 1 {
        next(term, seq)?;
    }
    term.check("journal next", "eof")
}

pub(super) fn replay(term: &mut Terminal) -> Result<()> {
    let mut baseline = None;
    for _ in 0..3 {
        term.check(SNAPSHOT, GRANT)?;
        let end = FINAL + BOOT;
        submit(term, 1, end + 2)?;
        // Drain mixed history through a two-entry queue without resubmitting.
        for seq in 1..end {
            next(term, seq)?;
        }
        term.check("journal next", "eof")?;
        term.check(FOLLOW, GRANT)?;
        submit(term, end, 1)?;
        term.check("journal next", "pending")?;
        term.check("journal close", "closed")?;
        let after = term.command("realm scope")?;
        if !after.starts_with("children=")
            || baseline.get_or_insert_with(|| after.clone()) != &after
        {
            return Err(format!("journal Channel Scope drift: {baseline:?} -> {after}").into());
        }
    }
    println!(
        "JOURNAL STREAM PASS: live follow, frozen snapshot, FIFO drain, byte-identical query entries and stable Scope"
    );
    Ok(())
}
