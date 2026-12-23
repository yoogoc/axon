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
    for seq in 0..capacity {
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
    term.check(r#"journal range {"first_seq":0,"limit":3}"#, "submitted")?;
    term.check("journal next", "pending")
}

pub(super) fn next(term: &mut Terminal, seq: u64) -> Result<()> {
    let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.journal.axi"))
        .map_err(|_| "bad journal schema")?;
    let row = term.command("journal next")?;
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

pub(super) fn freeze(term: &mut Terminal) -> Result<()> {
    term.check(SNAPSHOT, GRANT)
}

pub(super) fn drain_frozen(term: &mut Terminal) -> Result<()> {
    // Opened on a cold volume at seq 3, then a revert was committed before Range.
    term.check(r#"journal range {"first_seq":0,"limit":8}"#, "submitted")?;
    for seq in 0..3 {
        next(term, seq)?;
    }
    term.check("journal next", "eof")
}

pub(super) fn replay(term: &mut Terminal) -> Result<()> {
    let mut baseline = None;
    for _ in 0..3 {
        term.check(SNAPSHOT, GRANT)?;
        term.check(r#"journal range {"first_seq":1,"limit":12}"#, "submitted")?;
        // Seven rows through a two-entry completion queue; no new submissions.
        for seq in 1..8 {
            next(term, seq)?;
        }
        term.check("journal next", "eof")?;
        term.check(FOLLOW, GRANT)?;
        term.check(r#"journal range {"first_seq":8,"limit":1}"#, "submitted")?;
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
