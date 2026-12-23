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

pub fn run(scope: Handle, slot: OwnedHandle, line: &str) -> Result<Vec<u8>, Status> {
    let result = invoke(scope, slot, line).map_err(Status::as_raw);
    if let Ok(body) = result.encode_with_handles(0)
        && body.len() <= IPC_BUFFER_BYTES
    {
        return Ok(body);
    }
    Report::Err(Status::NO_RESOURCES.as_raw())
        .encode_with_handles(0)
        .map_err(|_| Status::BAD_STATE)
}

fn invoke(scope: Handle, mut slot: OwnedHandle, mut line: &str) -> Result<String, Status> {
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.fs.axi"))
        .map_err(|_| Status::BAD_STATE)?;
    let mut runtime = Runtime::new(scope)?;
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
        let id = axon_rt::axi::protocol_id(&slot)?;
        let protocol = doc
            .protocols
            .iter()
            .find(|p| p.id == id)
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
        let codec = MethodCodec::new(&doc, &[], &protocol.name, name)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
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
        let Some(next) = next else {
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
        line = next;
    }
}
