//! Drive the public root Slot and retain its returned Channel across commands.
use super::{Result, Terminal};

const OK: &str = r#"{"Ok":null}"#;
const GRANT: &str = r#"{"Ok":0}"#;
const CLOSED: &str = r#"{"Err":"Closed"}"#;
const TIMEOUT: &str = r#"{"Err":"TimedOut"}"#;
const BUSY: &str = r#"{"Err":"AddressInUse"}"#;
const RECEIVE: &str = r#"stream {"Receive":{"limit":448}}"#;
const EOF: &str = r#"{"Received":{"data":[]}}"#;
const SHUTDOWN: &str = r#"call net.socket shutdown {"direction":"Both"}"#;
const LOCAL: &str = "call net.socket local_addr {}";

fn connect(port: u16, timeout: u32) -> String {
    format!(
        r#"call net.socket connect {{"addr":{{"ip":{{"V4":{{"octets":[192,0,2,53]}}}},"port":{port}}},"timeout_ms":{timeout}}}"#
    )
}

fn exchange(term: &mut Terminal, port: u16) -> Result<()> {
    term.check(&connect(port, 1200), GRANT)?;
    term.check(
        LOCAL,
        r#"{"Ok":{"ip":{"V4":{"octets":[192,0,2,10]}},"port":"#,
    )?;
    term.check(&connect(port, 1200), BUSY)?;
    term.check(
        r#"call net.socket set_option {"value":{"NoDelay":{"enabled":true}}}"#,
        OK,
    )?;
    term.check(
        r#"stream {"Receive":{"limit":449}}"#,
        r#"{"Failed":{"error":"InvalidOption"}}"#,
    )?;
    // The 4-byte TX buffer must consume only a prefix of the request.
    let send = r#"stream {"Send":{"data":[0,255,65,88,89]}}"#;
    term.check(send, r#"{"Sent":{"length":4}}"#)?;
    term.check(r#"call net.socket shutdown {"direction":"Write"}"#, OK)?;
    term.check(send, r#"{"Failed":{"error":"Closed"}}"#)?;
    term.check(RECEIVE, r#"{"Received":{"data":[88,65,255,0]}}"#)?;
    term.check(RECEIVE, EOF)?;
    term.check("stream close", "closed")?;
    term.check(LOCAL, CLOSED)
}

pub(super) fn check(term: &mut Terminal) -> Result<()> {
    term.check(&connect(19004, 1000), r#"{"Err":"Refused"}"#)?;
    term.check(&connect(19005, 200), TIMEOUT)?;
    term.check(LOCAL, CLOSED)?;
    term.check(
        r#"call net.socket set_option {"value":{"SendBuffer":{"size":4}}}"#,
        OK,
    )?;
    term.check(
        r#"call net.socket set_option {"value":{"ReceiveBuffer":{"size":512}}}"#,
        OK,
    )?;
    term.check("realm egress deny 19009", "egress: ok")?;
    term.check(&connect(19009, 1200), r#"{"Err":"Refused"}"#)?;
    term.check("realm egress redirect 19009 19003", "egress: ok")?;
    exchange(term, 19009)?;
    term.check("realm egress off", "egress: ok")?;
    let before = super::graph_snapshot(term)?;
    term.check("realm replace net", "net generation=2 client=")?;
    exchange(term, 19003)?;
    term.check(
        r#"call net.resolver lookup {"name":"rebound.test"}"#,
        r#"{"Ok":[{"address":{"V4":{"octets":[192,0,2,53]}},"ttl_seconds":30}]}"#,
    )?;
    let after = super::graph_snapshot(term)?;
    let ([old], [new]) = (before.as_slice(), after.as_slice()) else {
        return Err("missing root graph during netd replacement".into());
    };
    if old.bindings != new.bindings
        || old.realm != new.realm
        || old.scopes.len() != old.bindings.len() + 1
        || old.scopes.len() != new.scopes.len()
        || old.scopes[0] != new.scopes[0]
    {
        return Err("netd replacement changed declarations or root Scope".into());
    }
    for (i, binding) in old.bindings.iter().enumerate() {
        let changed = old.scopes[i + 1].id != new.scopes[i + 1].id;
        if changed != axon_realmd::builtin::NETD.contains(&binding.key.as_str()) {
            return Err(format!("unexpected Scope transition for {}", binding.key).into());
        }
    }
    let warm = term.command("realm scope")?;
    exchange(term, 19003)?;
    let after = term.command("realm scope")?;
    if warm != after {
        return Err(format!("TCP Channel leaked Scope: {warm} -> {after}").into());
    }

    let accept = r#"call net.socket accept {"timeout_ms":1000}"#;
    term.check(accept, CLOSED)?;
    let listen = r#"call net.socket listen {"addr":{"ip":{"V4":{"octets":[0,0,0,0]}},"port":19007},"backlog":2}"#;
    term.check(&listen.replace("19007", "7"), BUSY)?;
    term.check(listen, OK)?;
    term.check(listen, BUSY)?;
    term.check(
        LOCAL,
        r#"{"Ok":{"ip":{"V4":{"octets":[192,0,2,10]}},"port":19007}}"#,
    )?;
    term.check(r#"call net.socket accept {"timeout_ms":50}"#, TIMEOUT)?;
    term.check(
        r#"call net.socket bind {"addr":{"ip":{"V4":{"octets":[0,0,0,0]}},"port":19001}}"#,
        OK,
    )?;
    term.check(r#"call net.socket send {"datagram":{"peer":{"ip":{"V4":{"octets":[192,0,2,53]}},"port":19006},"data":[1]}}"#, r#"{"Ok":1}"#)?;
    term.check(accept, GRANT)?;
    term.check(RECEIVE, r#"{"Received":{"data":[71,0,255]}}"#)?;
    term.check(
        r#"stream {"Send":{"data":[8,9]}}"#,
        r#"{"Sent":{"length":2}}"#,
    )?;
    term.check(RECEIVE, EOF)?;
    term.check(SHUTDOWN, OK)?;
    term.check(r#"call net.socket accept {"timeout_ms":0}"#, TIMEOUT)?;
    term.check(SHUTDOWN, OK)?;
    term.check(accept, CLOSED)?;
    term.check(LOCAL, r#""port":19001"#)?;
    term.check(SHUTDOWN, OK)?;
    term.check(LOCAL, CLOSED)
}
