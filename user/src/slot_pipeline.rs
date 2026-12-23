//! ash `call fs mount ... | lookup ... | read ...`. A pipe consumes the
//! previous reply's single Slot, never a handle number from console input.
use crate::file_call::Report;
use alloc::{format, string::String, vec::Vec};
use axon_abi::{Handle, Status, ipc::IPC_BUFFER_BYTES};
use axon_axi::{
    Annotation, Message,
    dynamic::{Error, MethodCodec, split_json},
    rpc::{CallError, Packet},
};
use axon_rt::{axi::Slot, executor::Runtime};
use axon_sys::OwnedHandle;

pub fn run(
    scope: Handle,
    region: Handle,
    slot: OwnedHandle,
    line: &str,
) -> Result<Vec<u8>, Status> {
    let result = invoke(scope, region, slot, line).map_err(Status::as_raw);
    if let Ok(body) = result.encode_with_handles(0)
        && body.len() <= IPC_BUFFER_BYTES
    {
        return Ok(body);
    }
    Report::Err(Status::NO_RESOURCES.as_raw())
        .encode_with_handles(0)
        .map_err(|_| Status::BAD_STATE)
}

struct Plan<'a, 'b> {
    calls: Vec<(MethodCodec<'a>, &'b str)>,
    batch: Vec<(MethodCodec<'a>, crate::stream_client::Operation)>,
}

// Validate every stage before allowing a create or write. This is not a
// transaction: an actual I/O failure cannot undo a preceding successful RPC.
fn plan<'a, 'b>(doc: &'a axon_axi::Document, mut line: &'b str) -> Result<Plan<'a, 'b>, Status> {
    let mut plan = Plan {
        calls: Vec::new(),
        batch: Vec::new(),
    };
    let mut streaming = false;
    let mut read_bytes = 0;
    let mut target = String::from("Filesystem");
    loop {
        let (name, input) = line.split_once(' ').ok_or(Status::INVALID_ARGS)?;
        let (json, rest) = split_json(input).map_err(|_| Status::INVALID_ARGS)?;
        let next = if rest.is_empty() {
            None
        } else {
            Some(
                rest.strip_prefix('|')
                    .map(str::trim_start)
                    .filter(|s| !s.is_empty())
                    .ok_or(Status::INVALID_ARGS)?,
            )
        };
        let protocol = doc
            .protocols
            .iter()
            .find(|p| p.name == target)
            .ok_or(Status::PROTOCOL_MISMATCH)?;
        let method = protocol
            .methods
            .iter()
            .find(|m| m.name == name)
            .ok_or(Status::NOT_FOUND)?;
        // This isolated client has no approval authority. Reject annotated
        // methods even when the current backend would also deny the write.
        if method.annotations.contains(&Annotation::RequiresApproval) {
            return Err(Status::ACCESS_DENIED);
        }
        let codec = MethodCodec::new(doc, &[], &protocol.name, name)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        let wire = codec
            .arguments()
            .encode_with_handles(json, 0)
            .map_err(|_| Status::INVALID_ARGS)?;
        if wire.len() > IPC_BUFFER_BYTES {
            return Err(Status::NO_RESOURCES);
        }
        if streaming {
            use crate::stream_client::Operation;
            let op = Operation::parse(name, &wire)?;
            if let Operation::Read(r) = &op {
                read_bytes += r.len as usize;
            }
            // Reserve space for the report header, result tags and errors.
            if plan.batch.len() == crate::file_stream::ENTRIES
                || read_bytes * 4 + 256 > IPC_BUFFER_BYTES
            {
                return Err(Status::NO_RESOURCES);
            }
            plan.batch.push((codec, op));
        } else {
            plan.calls.push((codec, json));
        }
        let Some(rest) = next else {
            return Ok(plan);
        };
        if streaming || (target == "Node" && name == "open_stream") {
            // Stream operations use the Node read/write JSON schemas but
            // travel over the returned Channel, never as further Slot calls.
            streaming = true;
            line = rest;
            continue;
        }
        let result = axon_axi::parse_type(method.result.as_deref().ok_or(Status::INVALID_ARGS)?)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        let [ok, _] = result.arguments.as_slice() else {
            return Err(Status::INVALID_ARGS);
        };
        let [child] = ok.arguments.as_slice() else {
            return Err(Status::INVALID_ARGS);
        };
        if result.name != "Result"
            || ok.name != "slot"
            || ok.array_len.is_some()
            || result.array_len.is_some()
        {
            return Err(Status::INVALID_ARGS);
        }
        target.clone_from(&child.name);
        line = rest;
    }
}

fn invoke(
    scope: Handle,
    region: Handle,
    mut slot: OwnedHandle,
    line: &str,
) -> Result<String, Status> {
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.fs.axi"))
        .map_err(|_| Status::BAD_STATE)?;
    let Plan { calls, batch } = plan(&doc, line)?;
    let mut steps = calls.into_iter();
    let mut runtime = Runtime::new(scope)?;
    loop {
        let (codec, json) = steps.next().ok_or(Status::INVALID_ARGS)?;
        // MethodCodec also checks the actual received Slot's full protocol ID.
        let target = Slot::new(runtime.reactor(), slot);
        let request = Packet {
            body: json,
            handles: Vec::new(),
        };
        let reply = runtime
            .block_on(codec.invoke(&target, request))?
            .map_err(|e| match e {
                CallError::Transport(s) => s,
                CallError::Body(Error::LimitExceeded) => Status::NO_RESOURCES,
                CallError::Body(Error::UnknownProtocol) => Status::PROTOCOL_MISMATCH,
                CallError::Body(_) => Status::INVALID_ARGS,
                CallError::AttachmentsRequired => Status::PROTOCOL_MISMATCH,
            })?;
        if steps.len() == 0 {
            if !batch.is_empty() && !reply.handles.is_empty() {
                let [end] = reply
                    .handles
                    .try_into()
                    .map_err(|_| Status::PROTOCOL_MISMATCH)?;
                return runtime.block_on(crate::stream_client::batch(
                    runtime.reactor(),
                    region,
                    end,
                    &batch,
                ))?;
            }
            return if reply.handles.is_empty() {
                Ok(reply.body)
            } else {
                // Keep the message-local indices meaningful without suggesting
                // that they are reusable after the client exits.
                Ok(format!(
                    r#"{{"result":{},"closed":{}}}"#,
                    reply.body,
                    reply.handles.len()
                ))
            };
        };
        if reply.handles.is_empty() && reply.body.starts_with(r#"{"Err":"#) {
            return Ok(reply.body);
        }
        let [child] = reply.handles.try_into().map_err(|_| Status::INVALID_ARGS)?;
        slot = child;
    }
}
