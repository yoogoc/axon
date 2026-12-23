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

pub(super) fn backfill(term: &mut Terminal, boot: &str, first: u64, services: usize) -> Result<()> {
    use axon_realmd::journal::wire::EventKind;
    let (early, mounted) = boot
        .split_once("vfsd: mounted dev.blk.0")
        .ok_or("missing mount")?;
    let (_, after) = mounted
        .split_once(&format!("journald: replayed {first} records"))
        .ok_or("wrong pre-backfill count")?;
    if !after.contains("journald: backfilled 2 early logs, lost=0") {
        return Err("missing ordered backfill".into());
    }
    let page = term.command(&format!(r#"call journal query {{"filter":{{"realm":0,"scope":null,"kind":null}},"range":{{"first_seq":{first},"limit":3}}}}"#))?;
    let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.journal.axi"))
        .map_err(|_| "bad journal schema")?;
    let bytes = Codec::new(&doc, &[], "Journal", "query", Part::Return)
        .map_err(|_| "bad query schema")?
        .encode(&page)
        .map_err(|_| "bad boot log JSON")?;
    let rows = QueryResponse::decode(&bytes)
        .map_err(|_| "bad boot logs")?
        .map_err(|_| "boot log query failed")?;
    let [a, b] = rows.as_slice() else {
        return Err(format!("wrong backfill count: {page}").into());
    };
    if a.time == 0 || a.time > b.time || a.scope == 0 || a.scope != b.scope {
        return Err("wrong boot log metadata".into());
    }
    let log = axon_axi::parse_and_validate(include_str!("../../../axi/axon.log.axi"))
        .map_err(|_| "bad log schema")?;
    let codec = Codec::for_type(&log, &[], "Record").map_err(|_| "bad log record schema")?;
    for (seq, entry, target, message) in [
        (
            first,
            a,
            "vfsd",
            "loaded /profile from early tmpfs root".to_string(),
        ),
        (
            first + 1,
            b,
            "realmd",
            format!("AXI profile planned {services} services"),
        ),
    ] {
        let expected = codec
            .encode(&format!(
                r#"{{"level":"Info","target":"{target}","message":"{message}","fields":{{}}}}"#
            ))
            .map_err(|_| "bad expected log bytes")?;
        let stamp = format!("{target}: {message} time={}", entry.time);
        if entry.seq != seq
            || entry.realm != 0
            || entry.kind != EventKind::Log
            || entry.payload.0 != expected
            || !early.lines().any(|line| line.ends_with(&stamp))
        {
            return Err(format!("unmatched pre-mount record {stamp}: {page}").into());
        }
    }
    println!("BOOT LOG PASS: two pre-mount AXI records at {first}, original timestamps and Scope");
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
    for seq in 2..capacity {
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

pub(super) fn follow(term: &mut Terminal) -> Result<()> {
    term.check(FOLLOW, GRANT)?;
    term.check(SNAPSHOT, r#"{"Err":"OutOfRange"}"#)?;
    term.check(
        r#"journal range {"first_seq":0,"limit":0}"#,
        "journal: Status(-1)",
    )?;
    term.check(r#"journal range {"first_seq":4,"limit":3}"#, "submitted")?;
    term.check("journal next", "pending")
}

pub(super) fn follow_log(term: &mut Terminal) -> Result<()> {
    term.check(FOLLOW, GRANT)?;
    term.check(r#"journal range {"first_seq":13,"limit":1}"#, "submitted")?;
    term.check("journal next", "pending")
}

pub(super) fn wait_log(term: &mut Terminal) -> Result<()> {
    // No query, durable write or shutdown may force the batch out here.
    let deadline = std::time::Instant::now() + super::TIMEOUT;
    loop {
        let row = term.command("journal next")?;
        if row != "pending" {
            compare(term, 13, row)?;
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

pub(super) fn boundary(term: &mut Terminal, first: u64) -> Result<()> {
    term.check(SNAPSHOT, GRANT)?;
    term.check(
        &format!(r#"journal range {{"first_seq":{first},"limit":6}}"#),
        "submitted",
    )?;
    for seq in first..first + 5 {
        next(term, seq)?;
    }
    term.check("journal next", "eof")
}

pub(super) fn freeze(term: &mut Terminal) -> Result<()> {
    term.check(SNAPSHOT, GRANT)
}

pub(super) fn drain_frozen(term: &mut Terminal) -> Result<()> {
    // The revert committed at seq 9 after open must not enter the snapshot.
    term.check(r#"journal range {"first_seq":0,"limit":12}"#, "submitted")?;
    for seq in 0..9 {
        next(term, seq)?;
    }
    term.check("journal next", "eof")
}

pub(super) fn replay(term: &mut Terminal) -> Result<()> {
    let mut baseline = None;
    for _ in 0..3 {
        term.check(SNAPSHOT, GRANT)?;
        term.check(r#"journal range {"first_seq":1,"limit":24}"#, "submitted")?;
        // Drain mixed history through a two-entry queue without resubmitting.
        for seq in 1..22 {
            next(term, seq)?;
        }
        term.check("journal next", "eof")?;
        term.check(FOLLOW, GRANT)?;
        term.check(r#"journal range {"first_seq":22,"limit":1}"#, "submitted")?;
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
